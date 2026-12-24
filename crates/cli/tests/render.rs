//! What the user actually sees.
//!
//! Every test here runs the real binary on a real pty against a scripted model,
//! and asserts on the terminal's grid — not on a byte stream, not on a mock
//! backend's idea of a frame. Two rendering bugs shipped because there was no
//! way to do that: the `⎿ 1` numbering that existed to work around results
//! landing under the wrong call, and a caret that sat at the end of the last
//! tool output instead of in the prompt. Both are pinned below.

#![cfg(unix)]

#[path = "render/agent_messages.rs"]
mod agent_messages;
#[path = "render/automatic_names.rs"]
mod automatic_names;
mod harness;
#[path = "render/live_forks.rs"]
mod live_forks;
#[path = "render/script_activity.rs"]
mod script_activity;

use harness::{Session, key, mask_timings, says};
use std::time::Duration;

/// Where the caret is, as a terminal reports it: zero-based column and row.
fn caret(pty: &harness::Pty) -> (usize, usize) {
    (pty.vt.cx, pty.vt.cy)
}

#[test]
fn a_child_reply_wakes_idle_root_and_is_rendered_once_as_a_reply() {
    let mut pty = Session::new(r#"{"steps":[
        {"calls":[{"id":"c1","name":"script","args":"{\"source\":\"agents.spawn({name:'helper',task:'report'});\"}"}]},
        {"finish_gate":{"entered":"root-entered","release":"root-release"},"calls":[{"id":"c2","name":"script","args":"{\"source\":\"return await agents.send('helper','include follow-up');\"}"}]},
        {"text":"Root parked."},
        {"text":"Root resumed."},
        {"agent":"helper","text":"Working.","finish_gate":{"entered":"helper-entered","release":"helper-release"}},
        {"agent":"helper","text":"Unique child answer."}
    ]}"#).size(100, 30).start();
    pty.type_text("delegate");
    pty.send(key::ENTER);
    // The follow-up must be sent while the helper is inside its first model
    // call, so it joins that turn; a delay would race the helper's startup.
    let entered = Session::directory().join("helper-entered");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !entered.exists() {
        assert!(std::time::Instant::now() < deadline, "helper never started");
        pty.pump_for(Duration::from_millis(20));
    }
    std::fs::write(Session::directory().join("root-release"), "release").unwrap();
    pty.until_volatile(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row.contains("Root parked."))
    });
    let parked = pty.vt.transcript().join("\n");
    assert!(!parked.contains("Unique child answer."), "{parked}");
    // The helper's first answer was held until the root's follow-up was queued
    // behind it, which is what makes the two requests one turn; a delay would
    // race the root's own speed.
    std::fs::write(Session::directory().join("helper-release"), "release").unwrap();
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row.contains("Root resumed."))
    });
    pty.settle();
    let transcript = pty.vt.transcript().join("\n");
    println!(
        "--- parked before child reply ---\n{parked}\n--- resumed after child reply ---\n{transcript}"
    );
    assert_eq!(
        transcript.matches("helper · REPLY").count(),
        1,
        "{transcript}"
    );
    assert_eq!(
        transcript.matches("Unique child answer.").count(),
        1,
        "{transcript}"
    );
    assert!(!transcript.contains("helper · NOTE"), "{transcript}");
    assert!(!transcript.contains("tasks collect"), "{transcript}");
    assert!(!transcript.contains("Task #"), "{transcript}");
    assert!(
        !transcript.contains("Background task notification"),
        "{transcript}"
    );
    assert!(!transcript.contains("agents finished"), "{transcript}");
    assert!(transcript.find("Root parked.").unwrap() < transcript.find("helper · REPLY").unwrap());
    assert!(transcript.find("helper · REPLY").unwrap() < transcript.find("Root resumed.").unwrap());
    assert!(pty.vt.prompt().is_some(), "root returned to an idle prompt");
}

#[test]
fn script_execution_shows_typescript_return_logs_and_grouped_failed_activity() {
    let source = "import { tools } from 'bruh';\nconst first = await tools.call('bash', { command: 'printf chain-token' });\nconst failedRead = await tools.call('read', { path: 'missing-script-file' }).then(() => false, () => true);\nconsole.log('chain log');\nexport default { length: first.length, failedRead };";
    let script = serde_json::json!({"steps":[
        {"calls":[{"id":"code","name":"script","args":serde_json::json!({"source":source}).to_string()}]},
        {"text":"Execution complete."}
    ]}).to_string();
    let mut pty = Session::new(&script).size(120, 40).start();
    pty.type_text("run the chain");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row.contains("Execution complete."))
    });
    let transcript = pty.vt.transcript().join("\n");
    println!("--- actual script execution ---\n{transcript}");
    // What it did, not how it was typed (RFC 0036): the source is in Ctrl-O.
    for expected in [
        "script · 2 calls",
        "    Ran       printf chain-token",
        "  ✘ Explored  Read missing-script-file",
        "missing-script-file: No such file or directory",
        "⎿ Logged chain log",
        "⎿ Returned { \"failedRead\": true }",
    ] {
        assert!(
            transcript.contains(expected),
            "missing {expected}: {transcript}"
        );
    }
    assert!(!transcript.contains("1 │ import"), "{transcript}");
    assert_eq!(transcript.matches("⎿ Returned").count(), 1, "{transcript}");
    // What it did, then logs, then the outcome.
    let at = |needle: &str| transcript.find(needle).unwrap();
    assert!(at("Ran ") < at("⎿ Logged") && at("⎿ Logged") < at("⎿ Returned"));
    assert!(!transcript.contains("✓"), "{transcript}");
    assert!(
        !transcript.contains("\\\"source\\\":"),
        "source is code, not escaped JSON: {transcript}"
    );
    assert!(
        !transcript.contains("nested-"),
        "nested operations are grouped, not fake provider calls: {transcript}"
    );
}

#[test]
fn script_failure_keeps_diagnostics_and_leaves_its_source_to_the_detail_view() {
    let source = format!(
        "{}throw new Error('execution exploded');\nexport default null;",
        "// context line\n".repeat(16)
    );
    let script = serde_json::json!({"steps":[
        {"calls":[{"id":"code","name":"script","args":serde_json::json!({"source":source}).to_string()}]},
        {"text":"Failure inspected."}
    ]}).to_string();
    let mut pty = Session::new(&script).size(100, 35).start();
    pty.type_text("run failing code");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row.contains("Failure inspected."))
    });
    let transcript = pty.vt.transcript().join("\n");
    println!("--- script diagnostic ---\n{transcript}");
    assert!(
        !transcript.contains("// context line"),
        "the source is in Ctrl-O: {transcript}"
    );
    for expected in [
        "✘ ",
        "ms script",
        "⎿ Error",
        "execution exploded",
        "script.ts:",
    ] {
        assert!(
            transcript.contains(expected),
            "missing {expected}: {transcript}"
        );
    }
    assert!(
        !transcript.contains("⎿ Return"),
        "failure did not return a value: {transcript}"
    );
}

#[test]
fn background_script_completion_has_a_summary_then_one_collected_report() {
    let source = "import { tools } from 'bruh';\nawait tools.call('bash', { command: 'sleep 1.5; printf completed' });\nconsole.log('background log');\nexport default { finished: true };";
    let script = serde_json::json!({"steps":[
        {"calls":[
            {"id":"code","name":"script","args":serde_json::json!({"source":source,"background":true}).to_string()}
        ]},
        {"text":"Background acknowledged."},
        {"calls":[{"id":"collect","name":"tasks","args":"{\"action\":\"collect\"}","future_id_from":"code"}]},
        {"text":"Collected report."}
    ]})
    .to_string();
    let mut pty = Session::new(&script).size(120, 40).start();
    pty.type_text("run slowly");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row.contains("Collected report."))
    });
    let transcript = pty.vt.transcript().join("\n");
    println!("--- background script ---\n{transcript}");
    let handle = transcript
        .lines()
        .find_map(|row| {
            row.trim()
                .strip_prefix("⎿ Running as task ")
                .and_then(|rest| rest.split_whitespace().next())
        })
        .expect("background script handle");
    let (owner, local) = handle.split_once(':').expect("scoped task handle");
    assert!(uuid::Uuid::parse_str(owner).is_ok(), "{handle}");
    assert_eq!(local, "1");
    for expected in [
        "Code execution report ready",
        "    Ran       sleep 1.5; printf completed",
        "⎿ Logged background log",
        "⎿ Returned { \"finished\": true }",
    ] {
        assert!(
            transcript.contains(expected),
            "missing {expected}: {transcript}"
        );
    }
    assert_eq!(transcript.matches("⎿ Returned").count(), 1, "{transcript}");
    assert_eq!(
        transcript.matches("1 │ import { tools }").count(),
        1,
        "{transcript}"
    );
    assert_eq!(
        transcript.matches("⎿ Logged background log").count(),
        1,
        "{transcript}"
    );
}

#[test]
fn an_empty_session_shows_a_prompt_and_a_status_bar() {
    let pty = Session::new(&says("hi")).size(60, 12).start();

    // Three idle rows: prompt, Powerline status, command/message line.
    let rows = pty.vt.rows();
    let prompt = pty.vt.prompt().unwrap();
    assert_eq!(
        rows[prompt], ">",
        "an empty prompt is the marker and nothing else"
    );
    assert!(rows[prompt + 1].contains("mock/mock-1"), "{rows:?}");
    assert!(rows[prompt + 1].contains("0/200k"), "{rows:?}");
    assert!(rows[prompt + 1].contains(''), "not a Powerline: {rows:?}");
    assert_eq!(rows[prompt + 2], "", "command line should start empty");
    assert_eq!(
        prompt + 2,
        rows.len() - 1,
        "the live region did not start against the bottom: {rows:?}"
    );

    // And the caret is in the prompt, two columns in, past the marker.
    assert_eq!(caret(&pty), (2, prompt));
}

#[test]
fn delayed_provider_metadata_does_not_block_the_prompt_or_draft() {
    // The delay is long next to how slow a loaded machine can be to start the
    // program and echo a keystroke, and each of the two lookups (effort levels,
    // then window) waits it out in turn, so the status is complete 8s after
    // the program starts. The bounds below are all under that.
    let script = r#"{"metadata_delay_ms":4000,"window":123000,"efforts":["medium"],"steps":[]}"#;
    let mut pty = Session::new(script).size(100, 20).start_unready();
    pty.until_volatile_within(Duration::from_secs(6), |vt| {
        vt.prompt().is_some() && vt.status().contains("WAITING")
    });
    assert!(!pty.vt.status().contains("0/123k"), "{}", pty.vt.screen());
    pty.type_text("draft before metadata");
    pty.until_volatile_within(Duration::from_secs(2), |vt| {
        vt.typed() == "draft before metadata"
    });
    assert!(!pty.vt.status().contains("0/123k"), "{}", pty.vt.screen());
    pty.until(|vt| {
        vt.status().contains("0/123k")
            && vt.status().contains("medium")
            && vt.typed() == "draft before metadata"
    });
}

#[test]
fn quit_does_not_wait_for_delayed_provider_metadata() {
    let script = r#"{"metadata_delay_ms":120000,"window":123000,"steps":[]}"#;
    let mut pty = Session::new(script).session().size(100, 20).start_unready();
    // Both bounds together stay under the 120s metadata delay, which is all
    // this asserts; tighter ones only measure how loaded the machine is.
    pty.until_volatile_within(Duration::from_secs(40), |vt| {
        vt.prompt().is_some() && vt.status().contains("WAITING")
    });
    pty.send(key::CTRL_D);
    pty.until_within(Duration::from_secs(40), |vt| {
        !vt.rows().iter().any(|row| row.contains('')) && vt.prompt().is_none()
    });
    assert!(pty.written().contains("\x1b[?2004l"));
    assert!(!pty.vt.transcript().join("").contains("0/123k"));
}

#[test]
fn delayed_provider_metadata_finishes_while_help_is_open() {
    // The two lookups wait the delay out in turn from program start, and Help
    // opens after that; pumping for longer than both therefore covers their end
    // whatever the load.
    let script = r#"{"metadata_delay_ms":4000,"window":123000,"efforts":["medium"],"steps":[]}"#;
    let mut pty = Session::new(script).size(100, 24).start_unready();
    pty.until_volatile_within(Duration::from_secs(6), |vt| {
        vt.prompt().is_some() && vt.status().contains("WAITING")
    });
    pty.type_text(":help");
    pty.send(key::ENTER);
    pty.until_volatile_within(Duration::from_secs(5), |vt| vt.screen().contains("Help"));
    pty.pump_for(Duration::from_millis(8300));
    assert!(pty.vt.screen().contains("Help"), "{}", pty.vt.screen());
    pty.send(key::ESC);
    pty.until_within(Duration::from_secs(5), |vt| {
        vt.prompt().is_some() && vt.status().contains("0/123k") && vt.status().contains("medium")
    });
    pty.type_text("draft after help");
    pty.until(|vt| vt.typed() == "draft after help" && vt.status().contains("0/123k"));
}

#[test]
fn startup_abbreviates_the_session_path_like_context_files() {
    let pty = Session::new(&says("hi"))
        .size(80, 12)
        .session()
        .context("project instructions")
        .start();

    let rows = pty.vt.transcript();
    assert!(
        rows.iter()
            .any(|row| row.starts_with("│ session       ~/.bruh/sessions/")
                && row.ends_with(".jsonl")),
        "{rows:?}"
    );
    assert!(
        rows.iter().any(|row| row == "│ instructions  ~/AGENTS.md"),
        "{rows:?}"
    );
}

#[test]
fn startup_shows_loaded_context_files() {
    let pty = Session::new(&says("hi"))
        .size(60, 12)
        .context("project instructions")
        .start();

    let rows = pty.vt.rows();
    assert!(
        rows.iter()
            .any(|row| row.contains("instructions") && row.contains("AGENTS.md")),
        "{rows:?}"
    );
}

#[test]
fn no_context_files_suppresses_startup_context() {
    let pty = Session::new(&says("hi"))
        .size(60, 12)
        .context("project instructions")
        .no_context()
        .start();

    let rows = pty.vt.rows();
    assert!(
        !rows.iter().any(|row| row.contains("AGENTS.md")),
        "{rows:?}"
    );
}

#[test]
fn colon_commands_use_the_line_below_the_powerline() {
    let mut pty = Session::new(&says("hi")).size(60, 12).start();

    pty.type_text(":effort");
    pty.until(|vt| vt.rows().iter().any(|row| row == ":effort"));

    let rows = pty.vt.rows();
    let command = rows.iter().position(|row| row == ":effort").unwrap();
    assert!(rows[command - 1].contains("mock/mock-1"), "{rows:?}");
    assert_eq!(caret(&pty), (":effort".len(), command));

    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("has no selectable effort"))
    });
    let prompt = pty.vt.prompt().unwrap();
    assert!(
        pty.vt.row(prompt + 2).contains("has no selectable effort"),
        "{:?}",
        pty.vt.rows()
    );
}

#[test]
fn help_opens_the_registered_command_catalog_and_restores_the_prompt() {
    let mut pty = Session::new(&says("must not be called"))
        .size(80, 24)
        .start();
    pty.type_text(":help");
    pty.send(key::ENTER);
    pty.until(|vt| vt.screen().contains("Help") && vt.screen().contains(":help"));
    pty.send(b"\x1b[F");
    pty.until(|vt| vt.screen().contains(":goal") && vt.screen().contains(":skill"));
    pty.resize(1, 1);
    pty.pump_for(Duration::from_millis(60));
    pty.resize(80, 24);
    pty.until_volatile(|vt| vt.size() == (80, 24) && vt.screen().contains("Help"));
    pty.send(key::ESC);
    pty.until(|vt| vt.prompt().is_some());
    assert!(
        !pty.vt
            .transcript()
            .join("\n")
            .contains("must not be called")
    );
}

#[test]
fn tab_completes_colon_command_names() {
    let mut pty = Session::new(&says("hi")).size(60, 12).start();

    pty.type_text(":co");
    pty.send(key::TAB);
    pty.until(|vt| vt.rows().iter().any(|row| row == ":compact"));

    let row = pty
        .vt
        .rows()
        .iter()
        .position(|row| row == ":compact")
        .unwrap();
    assert_eq!(caret(&pty), (":compact".len(), row));
}

#[test]
fn compact_command_runs_the_configured_compactor() {
    let script = r#"{
        "window": 200000,
        "steps": [
            {"text":"first answer"},
            {"text":"second answer"},
            {"text":"checkpoint"}
        ]
    }"#;
    let mut pty = Session::new(script).size(70, 16).start();

    for (prompt, answer) in [
        ("first question", "first answer"),
        ("second question", "second answer"),
    ] {
        pty.type_text(prompt);
        pty.send(key::ENTER);
        pty.until(|vt| vt.prompt().is_some() && vt.rows().iter().any(|row| row == answer));
    }
    pty.type_text(":compact");
    pty.send(key::ENTER);

    pty.until(|vt| {
        let prompt = vt.prompt().unwrap_or(0);
        vt.rows().iter().take(prompt).any(|row| {
            row.contains("compacted history: 4 items")
                && row.contains("3 in ")
                && (row.ends_with("ms") || row.ends_with('s'))
        })
    });
    pty.settle();
    assert!(
        pty.vt.rows().iter().any(|row| row == "  checkpoint"),
        "newly introduced summary was not displayed: {:#?}",
        pty.vt.rows()
    );
    assert_eq!(
        pty.vt
            .rows()
            .iter()
            .filter(|row| row.contains("compacted history: 4 items"))
            .count(),
        1,
        "compaction completion was shown in scrollback and the command row: {:#?}",
        pty.vt.rows()
    );
}

#[test]
fn naming_is_immediate_while_agent_commands_and_editing_remain_live_during_compaction() {
    use bruh_core::session_store::SessionStore;
    let script = r#"{"window":200000,"efforts":["low","medium","high"],"steps":[
        {"text":"checkpoint","delay_ms":4000},
        {"text":"followup answered"}
    ]}"#;
    let mut pty = Session::new(script)
        .session()
        .size(110, 22)
        .resume(vec![
            bruh_core::Item::user("old question"),
            bruh_core::Item::assistant("old answer"),
            bruh_core::Item::user("latest question"),
            bruh_core::Item::assistant("latest answer"),
        ])
        .start();
    pty.type_text(":compact");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.screen().contains("compacting…"));
    let root = Session::directory();
    let store = bruh_session_store::LocalStore::new(&root.join(".bruh")).unwrap();
    let path = Session::resume_journal();
    let before = std::fs::read(&path).unwrap();
    for command in [":name bedrock-ux", ":effort high"] {
        pty.type_text(command);
        pty.send(key::ENTER);
    }
    // Cycling is also queued; the two cycles start from the requested high.
    pty.send(b"\x1b[Z");
    pty.send(b"\x1b[Z");
    pty.type_text(":compact"); // coalesces with the running compaction
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.screen().contains("compacting…")
            && vt.status().contains("bedrock-ux")
            && vt.status().contains("medium (pending)")
            && store.metadata(&path).unwrap().name.as_deref() == Some("bedrock-ux")
    });
    assert!(!pty.vt.screen().contains("name bedrock-ux (queued)"));
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "renaming changed the journal"
    );
    pty.type_text("after compaction");
    pty.send(key::ENTER);
    pty.send(&key::paste("draft ☃\nsecond line"));
    pty.resize(90, 20);
    pty.until_volatile(|vt| {
        vt.screen().contains("compacting…")
            && vt.screen().contains("> draft ☃")
            && vt.screen().contains("second line")
    });
    pty.until(|vt| {
        vt.transcript().iter().any(|row| row == "followup answered")
            && vt.screen().contains("medium")
            && vt.screen().contains("bedrock-ux")
    });
    assert!(
        !pty.vt
            .rows()
            .iter()
            .find(|row| row.contains("WAITING"))
            .unwrap()
            .contains('*')
    );
    assert!(pty.vt.screen().contains("> draft ☃"));
    assert!(pty.vt.screen().contains("second line"));
    assert_eq!(
        pty.vt
            .transcript()
            .iter()
            .filter(|row| row.contains("compacted history:"))
            .count(),
        1
    );
    assert!(!pty.vt.screen().contains("script ran out"));
}

#[test]
fn cancelling_compaction_keeps_later_queued_settings() {
    let script = r#"{"window":200000,"efforts":["low","high"],"steps":[
        {"text":"should not finish","delay_ms":10000}
    ]}"#;
    let mut pty = Session::new(script)
        .session()
        .size(100, 18)
        .resume(vec![
            bruh_core::Item::user("old question"),
            bruh_core::Item::assistant("old answer"),
            bruh_core::Item::user("latest question"),
            bruh_core::Item::assistant("latest answer"),
        ])
        .start();
    pty.type_text(":compact");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.screen().contains("compacting…"));
    for command in [":effort high", ":name kept after cancel"] {
        pty.type_text(command);
        pty.send(key::ENTER);
    }
    pty.until_volatile(|vt| vt.status().contains("high (pending)"));
    pty.send(key::ESC);
    // Until the queued effort has been applied, not just shown pending: the
    // cancellation's own notice ("action cancelled") stays under the status
    // bar until the effort's result replaces it, and "high (pending)" alone
    // matched while it was still there. Bounded below the
    // compaction's 10 s, which is all it takes to show ESC cancelled it.
    pty.until_within(Duration::from_secs(8), |vt| {
        vt.status().contains("high")
            && !vt.status().contains("(pending)")
            && vt.status().contains("kept after cancel")
            && !vt.screen().contains("compacting…")
    });
    assert!(
        !pty.vt
            .transcript()
            .iter()
            .any(|row| row.contains("action cancelled"))
    );
    pty.send(key::CTRL_W);
    pty.until(|vt| {
        vt.screen().contains("Diagnostics")
            && vt.screen().contains("action cancelled")
            && vt.screen().contains("ERROR · command")
    });
    pty.send(key::ESC);
    pty.until(|vt| vt.prompt().is_some() && vt.status().contains("kept after cancel"));
    assert!(
        !pty.vt
            .transcript()
            .iter()
            .any(|row| row.contains("should not finish"))
    );
}

#[test]
fn naming_is_immediate_but_effort_and_compaction_queue_while_provider_and_tools_run() {
    let script = r#"{"window":200000,"efforts":["low","high"],"steps":[
        {"text":"streaming answer","chunk":4,"delta_delay_ms":250,
         "calls":[{"id":"wait","name":"sleep","args":"{\"ms\":1800}"}]},
        {"text":"tool loop finished"},
        {"text":"checkpoint"}
    ]}"#;
    let mut pty = Session::new(script)
        .session()
        .size(100, 20)
        .resume(vec![
            bruh_core::Item::user("old question"),
            bruh_core::Item::assistant("old answer"),
        ])
        .start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.screen().contains("stre"));
    pty.type_text(":name from provider");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.status().contains("PROVIDR") && vt.status().contains("from provider")
    });
    assert!(!pty.vt.screen().contains("name from provider (queued)"));
    pty.type_text(":effort high");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("high (pending)"));
    pty.until_volatile(|vt| vt.status().contains("TOOLCLL"));
    for command in [":name from tools", ":compact"] {
        pty.type_text(command);
        pty.send(key::ENTER);
    }
    pty.until_volatile(|vt| {
        vt.status().contains("TOOLCLL")
            && vt.status().contains("from tools")
            && vt.screen().contains("compact (queued)")
            && vt.status().contains("high (pending)")
    });
    assert!(!pty.vt.screen().contains("name from tools (queued)"));
    pty.until(|vt| {
        vt.status().contains("high")
            && vt.status().contains("from tools")
            && vt
                .transcript()
                .iter()
                .any(|row| row.contains("compacted history:"))
    });
    assert!(!pty.vt.screen().contains("Not allowed"));
    assert!(!pty.vt.status().contains('*'));
}

#[test]
fn compact_failure_keeps_its_cause_out_of_chat_scrollback() {
    let script = r#"{"window":200000,"steps":[]}"#;
    let mut pty = Session::new(script)
        .size(120, 14)
        .resume(vec![
            bruh_core::Item::user("first question"),
            bruh_core::Item::assistant("first answer"),
            bruh_core::Item::user("second question"),
            bruh_core::Item::assistant("second answer"),
        ])
        .start();

    pty.type_text(":compact");
    pty.send(key::ENTER);
    pty.send(key::CTRL_W);
    pty.until(|vt| {
        vt.screen().contains("Diagnostics")
            && vt
                .screen()
                .contains("compaction failed: mock script ran out at round trip 1")
    });
    pty.send(key::ESC);
    pty.until(|vt| vt.prompt().is_some() && vt.status().contains("WAITING"));
    // Its first line may still be on the command row under the status bar;
    // that is transient feedback, not conversation.
    let transcript = pty.vt.transcript();
    let live = pty.vt.rows().len() - pty.vt.prompt().unwrap();
    assert!(
        !transcript[..transcript.len() - live]
            .join("\n")
            .contains("compaction failed"),
        "compaction failure entered chat scrollback"
    );
}

#[test]
fn a_background_completion_is_visible_while_compaction_is_running() {
    let script = r#"{"window":200000,"steps":[
        {"calls":[{"id":"bg","name":"sleep","args":"{\"ms\":1000,\"background\":true}"}]},
        {"text":"started the task"},
        {"text":"checkpoint","delay_ms":2500},
        {"calls":[{"id":"collect","name":"tasks","args":"{\"action\":\"collect\"}","future_id_from":"bg"}]},
        {"text":"handled after compaction"}]}"#;
    let mut pty = Session::new(script)
        .size(80, 18)
        .resume(vec![
            bruh_core::Item::user("old question"),
            bruh_core::Item::assistant("old answer"),
        ])
        .start();
    pty.type_text("start it");
    pty.send(key::ENTER);
    pty.until(|vt| vt.transcript().iter().any(|row| row == "started the task"));
    pty.type_text(":compact");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.rows().iter().any(|row| row.contains("compacting…"))
            && vt
                .transcript()
                .iter()
                .any(|row| row.starts_with("  ⇣ task 1 sleep finished · "))
    });
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row == "handled after compaction")
    });
    let rows = pty.vt.transcript();
    assert_eq!(
        rows.iter()
            .filter(|row| row.starts_with("  ⇣ task 1 "))
            .count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.starts_with("> Background task notification."))
            .count(),
        1
    );
}

#[test]
fn typing_puts_the_text_and_the_caret_where_they_belong() {
    let mut pty = Session::new(&says("hi")).size(60, 12).start();

    pty.type_text("hello");
    pty.until(|vt| vt.rows().iter().any(|r| r == "> hello"));

    let row = pty.vt.prompt().unwrap();
    assert_eq!(caret(&pty), (7, row));

    // Left twice, and the caret moves without the text changing.
    pty.send(key::LEFT);
    pty.send(key::LEFT);
    pty.settle();
    assert_eq!(caret(&pty), (5, row));
    assert!(pty.vt.rows().iter().any(|r| r == "> hello"));
}

/// The prompt used to be one row that scrolled sideways. A long line now wraps,
/// and the continuation lines line up under the text rather than under the
/// marker.
#[test]
fn a_long_prompt_wraps_at_words_and_the_region_grows() {
    let mut pty = Session::new(&says("hi")).size(40, 12).start();

    pty.type_text("the quick brown fox jumps over the lazy dog");
    pty.until(|vt| {
        vt.rows()
            .iter()
            .any(|r| r.starts_with("  ") && r.contains("lazy"))
    });

    let rows = pty.vt.trimmed();
    let at = rows.iter().position(|r| r.starts_with("> ")).unwrap();
    assert_eq!(rows[at], "> the quick brown fox jumps over the");
    assert_eq!(rows[at + 1], "  lazy dog");
    // The caret is at the end of the second row, past its two-column indent.
    let marker = pty.vt.prompt().unwrap();
    assert_eq!(caret(&pty), (2 + "lazy dog".len(), marker + 1));
}

/// The headline binding, on a terminal that can actually report it.
#[test]
fn shift_enter_inserts_a_newline_where_the_terminal_can_say_so() {
    let mut pty = Session::new(&says("hi")).size(40, 12).kitty().start();

    pty.type_text("one");
    pty.send(key::SHIFT_ENTER);
    pty.type_text("two");
    pty.until(|vt| vt.rows().iter().any(|r| r == "  two"));

    let rows = pty.vt.trimmed();
    let at = rows.iter().position(|r| r == "> one").unwrap();
    assert_eq!(&rows[at..at + 2], ["> one", "  two"]);
}

#[test]
fn typing_on_a_second_prompt_line_repaints_without_rebuilding_the_region() {
    let mut pty = Session::new(&says("hi")).size(40, 12).start();

    pty.type_text("one");
    pty.send(key::CTRL_J);
    pty.type_text("t");
    pty.until(|vt| vt.rows().iter().any(|r| r == "  t"));

    let before = pty.vt.prompt();
    let at = pty.raw.len();
    pty.type_text("w");
    pty.until(|vt| vt.rows().iter().any(|r| r == "  tw"));

    assert_eq!(pty.vt.prompt(), before);
    assert!(live_frame(&pty.vt));
    let paint = &pty.raw[at..];
    assert!(
        !paint.contains(&b'\n') && !paint.windows(4).any(|bytes| bytes == b"\x1b[6n"),
        "an ordinary second-line keystroke reserved rows or queried the cursor: {:?}",
        String::from_utf8_lossy(paint)
    );
}

/// And the two that survive a terminal that cannot.
#[test]
fn alt_enter_and_ctrl_j_are_the_fallback_newlines() {
    for newline in [key::ALT_ENTER, key::CTRL_J] {
        let mut pty = Session::new(&says("hi")).size(40, 12).start();
        pty.type_text("one");
        pty.send(newline);
        pty.type_text("two");
        pty.until(|vt| vt.rows().iter().any(|r| r == "  two"));

        let rows = pty.vt.trimmed();
        let at = rows.iter().position(|r| r == "> one").unwrap();
        assert_eq!(&rows[at..at + 2], ["> one", "  two"], "{newline:?}");
    }
}

/// Deleting back through a newline takes the row off the prompt. The region
/// keeps it — a shrink would move the status bar — but nothing of the deleted
/// line is left on screen.
#[test]
fn the_prompt_gives_up_its_row_when_the_line_goes_away() {
    let mut pty = Session::new(&says("hi")).size(40, 12).start();
    let before = pty.vt.trimmed().len();

    pty.type_text("one");
    pty.send(key::CTRL_J);
    pty.type_text("two");
    pty.until(|vt| vt.rows().iter().any(|r| r == "  two"));
    assert_eq!(pty.vt.trimmed().len(), before + 1);

    for _ in 0..7 {
        pty.send(key::BACKSPACE);
    }
    pty.until(|vt| vt.typed().is_empty());
    assert!(!pty.vt.rows().iter().any(|r| r == "  two"));
}

/// A paste is not typing: replayed as keystrokes it would submit at the first
/// newline and lose the rest.
#[test]
fn a_pasted_paragraph_arrives_whole_instead_of_submitting() {
    let mut pty = Session::new(&says("hi")).size(40, 12).start();

    pty.send(&key::paste("first\nsecond\nthird"));
    pty.until(|vt| vt.rows().iter().any(|r| r == "  third"));

    let rows = pty.vt.trimmed();
    let at = rows.iter().position(|r| r == "> first").unwrap();
    assert_eq!(&rows[at..at + 3], ["> first", "  second", "  third"]);
}

/// Terminal clipboard transports commonly send CR, not LF, even inside a
/// bracketed paste. Exercise the real parser rather than inserting into Input.
#[test]
fn clipboard_line_endings_render_as_lines_without_submitting() {
    for separator in ["\n", "\r\n", "\r"] {
        let mut pty = Session::new(&says("clipboard answer")).size(40, 12).start();
        pty.send(&key::paste(&["first", "second", "third"].join(separator)));
        pty.until(|vt| vt.transcript().iter().any(|r| r.contains("third")));
        let rows = pty.vt.trimmed();
        let at = rows
            .iter()
            .position(|r| r == "> first")
            .unwrap_or_else(|| panic!("separator {separator:?}: {rows:#?}"));
        assert_eq!(
            &rows[at..at + 3],
            ["> first", "  second", "  third"],
            "separator {separator:?}: {rows:#?}"
        );
        assert_eq!(
            caret(&pty),
            (
                7,
                pty.vt.rows().iter().position(|r| r == "  third").unwrap()
            )
        );
        pty.send(key::ENTER);
        pty.until(|vt| vt.transcript().iter().any(|r| r == "clipboard answer"));
        let transcript = pty.vt.transcript();
        for row in ["> first", "  second", "  third"] {
            assert_eq!(
                transcript.iter().filter(|r| *r == row).count(),
                1,
                "separator {separator:?}: {transcript:#?}"
            );
        }
    }
}

#[test]
fn a_resize_inside_a_fragmented_paste_cannot_insert_terminal_replies_into_the_draft() {
    let mut pty = Session::new(&says("paste survived")).size(60, 20).start();
    pty.send(b"\x1b[200~fragment-");
    pty.settle();
    pty.resize(50, 14);
    for _ in 0..20 {
        pty.pump(Duration::from_millis(10));
    }
    pty.send(b"complete\x1b[201~");
    pty.until(|vt| vt.screen().contains("complete"));
    assert_eq!(pty.vt.typed(), "fragment-complete", "{}", pty.vt.screen());
    pty.send(key::ENTER);
    pty.until(|vt| vt.transcript().iter().any(|r| r == "paste survived"));
    let transcript = pty.vt.transcript();
    assert_eq!(
        transcript
            .iter()
            .filter(|r| *r == "> fragment-complete")
            .count(),
        1,
        "{transcript:#?}"
    );
}

#[test]
fn a_large_clipboard_paste_survives_the_parser_echo_later_turn_and_history() {
    let tokens: Vec<_> = (0..8_000).map(|i| format!("paste-{i:05}")).collect();
    let text = tokens.join(" ");
    let script = serde_json::json!({"window": 200000, "steps": [
        {"text": "Large clipboard accepted."}, {"text": "Later response."}
    ]})
    .to_string();
    let mut pty = Session::new(&script).size(80, 20).start();
    pty.send(&key::paste(&text));
    pty.until_within(Duration::from_secs(20), |vt| {
        vt.screen().contains("paste-07999")
    });
    assert!(!pty.vt.screen().contains("paste-00000"));
    pty.resize(40, 12);
    pty.until(|vt| vt.screen().contains("paste-07999"));
    pty.resize(80, 20);
    pty.until(|vt| vt.screen().contains("paste-07999"));
    pty.send(key::ENTER);
    pty.until_within(Duration::from_secs(20), |vt| {
        vt.screen().contains("Large clipboard accepted.")
    });
    pty.send(&key::paste("later\r\nmessage"));
    pty.send(key::ENTER);
    pty.until(|vt| vt.screen().contains("Later response."));
    let transcript = pty.vt.transcript().join("\n");
    let seen: Vec<_> = transcript
        .split_whitespace()
        .filter(|word| word.starts_with("paste-"))
        .collect();
    assert_eq!(seen, tokens);
    assert_eq!(
        transcript.lines().filter(|line| line.contains('')).count(),
        1
    );
    pty.send(key::UP); // last, multiline message
    pty.until(|vt| vt.screen().contains("> later"));
    pty.send(key::UP); // to its first logical line
    pty.send(key::UP); // previous history entry: the large paste
    pty.until(|vt| vt.screen().contains("paste-07999"));
    pty.send(key::CTRL_A);
    pty.until(|vt| vt.screen().contains("> paste-00000"));
    pty.send(key::CTRL_C);
    pty.until(|vt| vt.typed().is_empty());
    assert_eq!(
        pty.vt
            .transcript()
            .join("\n")
            .split_whitespace()
            .filter(|word| word.starts_with("paste-"))
            .count(),
        tokens.len()
    );
}

#[test]
fn pasted_tab_indentation_is_visible_in_the_editor_and_echo() {
    let mut pty = Session::new(&says("clipboard answer")).size(40, 12).start();
    pty.send(&key::paste("code:\n\talpha\n\t\tbeta"));
    pty.until(|vt| vt.transcript().iter().any(|r| r.contains("beta")));
    let rows = pty.vt.rows();
    assert!(rows.iter().any(|r| r == "      alpha"), "{rows:#?}");
    assert!(rows.iter().any(|r| r == "          beta"), "{rows:#?}");
    assert_eq!(pty.vt.cx, 14);
    pty.send(key::ENTER);
    pty.until(|vt| vt.transcript().iter().any(|r| r == "clipboard answer"));
    let rows = pty.vt.transcript();
    assert!(rows.iter().any(|r| r == "      alpha"), "{rows:#?}");
    assert!(rows.iter().any(|r| r == "          beta"), "{rows:#?}");
}

/// Follow clipboard input through the entire lifecycle, not just its first
/// paint: editing/cropping, resizing, queued delivery, streaming, history and
/// journal replay. The durable bytes must not become their display projection.
#[test]
fn clipboard_survives_edit_queue_stream_history_and_session_replay() {
    use bruh_core::session_store::SessionStore;
    let home = tempfile::tempdir().unwrap();
    let store = bruh_session_store::LocalStore::new(&home.path().join(".bruh")).unwrap();
    let journal = home.path().join(".bruh/sessions/clipboard.jsonl");
    drop(
        store
            .create(
                &journal,
                &bruh_core::session::Meta {
                    provider: bruh_core::provider::ProviderId::default_instance("mock"),
                    model: "mock-1".into(),
                    cwd: home.path().display().to_string(),
                },
            )
            .unwrap(),
    );
    harness::tool_mode::pin_standard_tools(home.path());
    let script = home.path().join("script.json");
    std::fs::write(&script, serde_json::json!({"window": 200000, "steps": [
        {"calls": [{"id": "pause", "name": "sleep", "args": "{\"ms\":1800}"}]},
        {"text": "| Paste | State |\n| --- | --- |\n| delivered | intact |\n\nClipboard stream done.",
         "chunk": 3, "delta_delay_ms": 20},
        {"text": "Clipboard later turn done."}
    ]}).to_string()).unwrap();
    let spawn = || {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_bruh"));
        command
            .args([
                "--provider",
                "mock/default",
                "--no-browser",
                "--no-desktop",
                "--no-context-files",
                "--resume",
            ])
            .arg(&journal)
            .env("HOME", home.path())
            // A daemon on this machine must not adopt the test's session.
            .env_remove("XDG_RUNTIME_DIR")
            .env("TERM", "xterm-256color")
            .env("LANG", "C.UTF-8")
            .env(bruh_core::mock::SCRIPT_ENV, &script)
            .current_dir(home.path());
        let mut pty = harness::Pty::spawn(command, 60, 20).unwrap();
        pty.until(|vt| vt.prompt().is_some());
        pty
    };
    let mut pty = spawn();
    let mut lines: Vec<_> = (0..24).map(|i| format!("clip-row-{i:02}")).collect();
    lines[1] = "\t日本".into();
    lines[2] = String::new();
    // A trailing CR leaves a real blank edit row, not a submitted message.
    pty.send(&key::paste(&(lines.join("\r") + "\r")));
    pty.until(|vt| vt.screen().contains("clip-row-23"));
    assert!(
        !pty.vt.screen().contains("clip-row-00"),
        "long draft should crop"
    );
    assert!(
        store.load(&journal).unwrap().items.is_empty(),
        "paste submitted itself"
    );
    for _ in 0..24 {
        pty.send(key::UP);
    }
    pty.until(|vt| vt.screen().contains("> clip-row-00"));
    pty.send(key::CTRL_A);
    pty.type_text("edited-");
    lines[0].insert_str(0, "edited-");
    pty.until(|vt| vt.screen().contains("> edited-clip-row-00"));
    for (cols, rows) in [(24, 12), (90, 26), (60, 20)] {
        pty.resize(cols, rows);
        pty.until(|vt| vt.screen().contains("> edited-clip-row-00"));
        assert_eq!(pty.vt.cx, 9);
    }
    pty.send(key::CTRL_P);
    pty.until_volatile(|vt| vt.screen().contains("Choose model"));
    pty.send(key::ESC);
    pty.until(|vt| vt.screen().contains("> edited-clip-row-00"));
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("TOOLCLL"));
    let queued = "queued-head\n\tqueued-body\nqueued-tail";
    pty.send(&key::paste(&queued.replace('\n', "\r\n")));
    pty.until_volatile(|vt| vt.screen().contains("queued-tail"));
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.screen().contains("⇢ queued-head … (+2 lines)"));
    let draft = "draft-head\n\tdraft-body\n\tdraft-tail";
    pty.send(&key::paste(draft));
    pty.until_volatile(|vt| vt.screen().contains("draft-tail"));
    pty.vt.capture_frames = true;
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|r| r == "Clipboard stream done.")
    });
    for frame in &pty.vt.frames {
        assert_eq!(
            frame.iter().filter(|r| r.contains('')).count(),
            1,
            "{frame:#?}"
        );
        for row in ["> draft-head", "      draft-body", "      draft-tail"] {
            assert_eq!(frame.iter().filter(|r| *r == row).count(), 1, "{frame:#?}");
        }
    }
    pty.vt.capture_frames = false;
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|r| r == "Clipboard later turn done.")
    });
    let expected = vec![
        lines.join("\n") + "\n",
        queued.to_string(),
        draft.to_string(),
    ];
    let loaded = store.load(&journal).unwrap();
    let users: Vec<_> = loaded
        .items
        .iter()
        .filter_map(|item| match item {
            bruh_core::Item::Message {
                role: bruh_core::item::Role::User,
                text,
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        users, expected,
        "presentation changed or lost durable input"
    );
    let verify = |pty: &harness::Pty| {
        let transcript = pty.vt.transcript();
        for row in [
            "> edited-clip-row-00",
            "      日本",
            "  clip-row-23",
            "> queued-head",
            "      queued-body",
            "  queued-tail",
            "> draft-head",
            "      draft-body",
            "      draft-tail",
            "Clipboard stream done.",
            "Clipboard later turn done.",
        ] {
            assert_eq!(
                transcript.iter().filter(|r| *r == row).count(),
                1,
                "missing or repeated {row:?}: {transcript:#?}"
            );
        }
        assert_eq!(transcript.iter().filter(|r| r.contains('')).count(), 1);
        assert!(
            !transcript.iter().any(|r| r.contains("⇢")),
            "stale queue: {transcript:#?}"
        );
    };
    verify(&pty);
    pty.send(key::UP);
    pty.until(|vt| vt.screen().contains("> draft-head"));
    assert!(pty.vt.screen().contains("      draft-tail"));
    pty.send(key::CTRL_C);
    pty.until(|vt| vt.typed().is_empty());
    verify(&pty);
    drop(pty);
    let replay = spawn();
    verify(&replay);
    assert_eq!(
        store.load(&journal).unwrap().items.len(),
        loaded.items.len()
    );
}

#[test]
fn restored_usage_is_in_the_first_status_bar() {
    let pty = Session::new(&says("unused"))
        .resume(vec![bruh_core::Item::assistant("old answer")])
        .resume_usage(vec![bruh_core::Usage {
            input: 53_000_000,
            output: 5_000_000,
            ..Default::default()
        }])
        .size(100, 14)
        .start();

    assert!(pty.vt.status().contains("53M↑|5M↓"), "{}", pty.vt.status());
}

#[test]
fn resumed_history_is_in_scrollback_before_the_first_prompt() {
    let mut items = vec![
        bruh_core::Item::user("old question"),
        bruh_core::Item::ToolCall {
            id: "c".into(),
            name: "bash".into(),
            args: r#"{"command":"pwd"}"#.into(),
            opaque: None,
        },
        bruh_core::Item::ToolCall {
            id: "d".into(),
            name: "bash".into(),
            args: r#"{"command":"git status"}"#.into(),
            opaque: None,
        },
        bruh_core::Item::ToolResult {
            id: "c".into(),
            output: "/old/project".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            presentation: None,
            synthetic: None,
            elapsed: Some(Duration::from_secs(30)),
            images: Vec::new(),
        },
        bruh_core::Item::ToolResult {
            id: "d".into(),
            output: "clean".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            is_error: false,
            presentation: None,
            synthetic: None,
            elapsed: Some(Duration::from_secs(90)),
            images: Vec::new(),
        },
    ];
    // More than one scrollback insertion chunk: startup must stay ordered without
    // allocating a terminal-sized buffer for the whole resumed transcript.
    items.extend((0..520).map(|i| bruh_core::Item::assistant(format!("checkpoint {i:03}"))));
    items.push(bruh_core::Item::assistant("old answer"));
    let pty = Session::new(&says("new answer"))
        .resume(items)
        .size(60, 14)
        .start();

    let transcript = pty.vt.transcript();
    for expected in [
        "> old question",
        "  ❯ 30.0s bash pwd",
        "  ⎿ /old/project",
        "  ❯ 1m30s bash git status",
        "  ⎿ clean",
        "checkpoint 000",
        "checkpoint 519",
        "old answer",
    ] {
        assert_eq!(
            transcript
                .iter()
                .filter(|row| row.as_str() == expected)
                .count(),
            1,
            "resumed row missing or duplicated: {expected}\n{transcript:#?}"
        );
    }
    let positions: Vec<_> = [
        "  ❯ 30.0s bash pwd",
        "  ⎿ /old/project",
        "  ❯ 1m30s bash git status",
        "  ⎿ clean",
    ]
    .iter()
    .map(|expected| transcript.iter().position(|row| row == expected).unwrap())
    .collect();
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "{transcript:#?}"
    );
}

/// Startup writes resumed history before the key reader exists. A resize in
/// the middle of that insertion therefore has no event loop to rescue it; the
/// terminal backend itself must converge on the new geometry without losing
/// or duplicating the append-only history.
#[test]
fn resizing_during_large_resume_rendering_preserves_history_and_places_the_prompt() {
    let items = (0..3000)
        .map(|i| bruh_core::Item::assistant(format!("checkpoint {i:04}")))
        .collect();
    let mut pty = Session::new(&says("unused"))
        .resume(items)
        .size(50, 14)
        .start_unready();

    pty.until_volatile_within(Duration::from_secs(20), |vt| {
        vt.prompt().is_none() && vt.transcript().iter().any(|row| row == "checkpoint 0100")
    });
    pty.grow_below(28);
    pty.resize(72, 28);
    pty.until_within(Duration::from_secs(20), |vt| {
        vt.size() == (72, 28) && vt.prompt() == Some(25)
    });

    let rows = pty.vt.rows();
    assert_eq!(
        rows.iter().filter(|row| row.contains('')).count(),
        1,
        "{}",
        numbered(&rows)
    );
    let transcript = pty.vt.transcript();
    for checkpoint in ["checkpoint 0000", "checkpoint 0100", "checkpoint 2999"] {
        assert_eq!(
            transcript
                .iter()
                .filter(|row| row.as_str() == checkpoint)
                .count(),
            1,
            "{checkpoint} was lost or duplicated during startup resize; tail: {:#?}",
            transcript.iter().rev().take(30).collect::<Vec<_>>()
        );
    }
}

/// The history renderer finishes layout before insertion starts. Rows still
/// queued when the terminal narrows must be fitted again, not clipped by the
/// smaller ratatui buffer.
#[test]
fn narrowing_during_resume_refits_the_queued_rows() {
    let items = (0..3000)
        .map(|i| {
            bruh_core::Item::assistant(format!("head-{i:04} {} tail-{i:04}", "padding ".repeat(5)))
        })
        .collect();
    let mut pty = Session::new(&says("unused"))
        .resume(items)
        .size(80, 20)
        .start_unready();
    pty.until_volatile_within(Duration::from_secs(20), |vt| {
        vt.transcript().iter().any(|row| row.contains("head-0100"))
    });
    pty.stop();
    pty.pump_for(Duration::from_millis(30));
    assert!(
        !pty.vt
            .transcript()
            .iter()
            .any(|row| row.contains("head-2999"))
    );
    pty.resize(30, 20);
    pty.resume();
    pty.until_within(Duration::from_secs(20), |vt| {
        vt.prompt().is_some() && vt.status().contains("WAITING")
    });
    let transcript = pty.vt.transcript().join("\n");
    for i in 2000..3000 {
        for marker in [format!("head-{i:04}"), format!("tail-{i:04}")] {
            assert_eq!(
                transcript.matches(&marker).count(),
                1,
                "lost or duplicated {marker}"
            );
        }
    }
}

#[test]
fn a_turn_puts_the_question_and_the_answer_in_scrollback() {
    let mut pty = Session::new(&says("Hello back.")).size(60, 12).start();

    pty.type_text("say hello");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "Hello back."));

    let seen = pty.vt.trimmed();
    let question = seen.iter().position(|r| r == "> say hello").unwrap();
    let answer = seen.iter().position(|r| r == "Hello back.").unwrap();
    assert!(question < answer, "{seen:?}");
    // The prompt is empty again and the caret is back in it.
    assert!(
        pty.vt.typed().is_empty(),
        "the prompt did not clear: {seen:?}"
    );
    assert!(answer < seen.len(), "{seen:?}");
}

#[test]
fn running_command_preview_uses_terminal_width_and_recovers_after_resize() {
    let command = format!(
        "export BRUH_PREVIEW={}; printf 'meaningful command'; while [ ! -f preview-release ]; do sleep 0.05; done",
        "x".repeat(80)
    );
    let script = serde_json::json!({"steps": [
        {"calls": [{"id": "preview", "name": "bash", "args": serde_json::json!({"command": command}).to_string()}]},
        {"text": "preview complete"}
    ]}).to_string();
    let root = Session::directory();
    let mut pty = Session::new(&script).size(240, 20).start();
    pty.type_text("run the preview fixture");
    pty.send(key::ENTER);
    // A long one-liner runs as a row per command, so the setup cannot hide
    // the command that matters.
    let setup = format!("bash export BRUH_PREVIEW={};", "x".repeat(80));
    let rows = [
        "  │ printf 'meaningful command';",
        "  │ while [ ! -f preview-release ]; do sleep 0.05; done",
    ];
    let whole = |vt: &harness::vt::Vt| {
        let shown = vt.rows();
        shown.iter().any(|row| row.ends_with(&setup))
            && rows.iter().all(|want| shown.iter().any(|row| row == want))
    };
    pty.until_volatile(whole);
    pty.resize(80, 20);
    pty.until_volatile(|vt| {
        let shown = vt.rows();
        shown
            .iter()
            .any(|row| row.contains("bash export BRUH_PREVIEW=") && row.ends_with('…'))
            && shown.iter().any(|row| row == rows[0])
    });
    pty.resize(240, 20);
    pty.until_volatile(whole);
    std::fs::write(root.join("preview-release"), "go").unwrap();
    pty.until(|vt| vt.status().contains("WAITING") && vt.screen().contains("preview complete"));
    let transcript = pty.vt.transcript();
    assert!(
        transcript.iter().any(|row| row.ends_with(&setup)),
        "{transcript:#?}"
    );
    for want in rows {
        assert!(transcript.iter().any(|row| row == want), "{transcript:#?}");
    }
}

/// A bash call whose command has a pipe, a quoted string, a variable and a
/// heredoc, so every row of it has something for the grammar to colour.
const COLOURED_COMMAND: &str =
    "printf 'coloured %s\\n' \"$HOME\" | cat\ncat <<'EOF'\nheredoc body\nEOF";

fn coloured_command_script() -> String {
    bash_script(&[COLOURED_COMMAND])
}

/// A long one-liner as models write them: chained with `;`, `&&` and `||`, a
/// separator inside quotes, a pipe after a chain, and a closing comment.
const ONE_LINER: &str = "printf 'split; rows\\n' && printf '%s\\n' \"$HOME\" 2>&1 | head -1; echo second command done || echo never; true # the end";

/// The mock model calls bash once per command, then says it is done.
fn bash_script(commands: &[&str]) -> String {
    let mut steps: Vec<_> = commands
        .iter()
        .enumerate()
        .map(|(n, command)| {
            let args = serde_json::json!({ "command": command }).to_string();
            serde_json::json!({"calls": [{"id": format!("sh{n}"), "name": "bash", "args": args}]})
        })
        .collect();
    steps.push(serde_json::json!({"text": "command complete"}));
    serde_json::json!({ "steps": steps }).to_string()
}

#[test]
fn a_long_one_liner_lands_on_the_terminal_a_command_per_row_in_its_colours() {
    assert!(ONE_LINER.len() > 100);
    let mut pty = Session::new(&bash_script(&[ONE_LINER]))
        .size(120, 30)
        .start();
    pty.type_text("run the one-liner");
    pty.send(key::ENTER);
    pty.until(|vt| vt.status().contains("WAITING") && vt.screen().contains("command complete"));

    let rows = pty.vt.rows();
    let heading = rows
        .iter()
        .position(|row| row.contains("bash printf"))
        .unwrap_or_else(|| panic!("no command heading:\n{rows:#?}"));
    let (_, first) = rows[heading].split_once("bash ").unwrap();
    let shown: Vec<&str> = std::iter::once(first)
        .chain(rows[heading + 1..heading + 5].iter().map(|row| {
            row.strip_prefix("  │ ")
                .unwrap_or_else(|| panic!("no gutter on {row:?}"))
        }))
        .collect();
    // Broken only between commands; the quoted `;` and the pipe stay put,
    // and every separator ends its row.
    assert_eq!(
        shown,
        [
            "printf 'split; rows\\n' &&",
            "printf '%s\\n' \"$HOME\" 2>&1 | head -1;",
            "echo second command done ||",
            "echo never;",
            "true # the end",
        ],
        "{rows:#?}"
    );
    assert!(
        rows[heading + 5].starts_with("  ⎿ split; rows"),
        "{rows:#?}"
    );

    let column = |row: usize, needle: &str| {
        let at = rows[row].find(needle).unwrap();
        rows[row][..at].chars().count()
    };
    let fg = |row: usize, needle: &str| pty.vt.fg_at(column(row, needle), row);
    let name = fg(heading, "printf");
    assert!(name.is_some(), "{rows:#?}");
    // A row under the gutter is coloured as it was on one line.
    assert_eq!(fg(heading + 1, "printf"), name);
    assert_eq!(fg(heading + 2, "echo"), name);
    assert_eq!(fg(heading + 4, "true"), name);
    let string = fg(heading, "'split");
    assert!(string.is_some() && string != name);
    assert_eq!(fg(heading + 1, "'%s"), string);
    let variable = fg(heading + 1, "HOME");
    assert!(variable.is_some() && variable != string);
    let comment = fg(heading + 4, "# the end");
    assert!(comment.is_some() && comment != name);
    assert!(
        pty.vt
            .italic_at(column(heading + 4, "# the end"), heading + 4)
    );
    // An argument keeps the terminal's colour, as a `;` does on one line,
    // and the gutter stays quiet.
    assert_eq!(fg(heading + 2, "second"), None);
    let semicolon = rows[heading + 1].chars().count() - 1;
    assert_eq!(pty.vt.fg_at(semicolon, heading + 1), None);
    assert!(!pty.vt.dim_at(semicolon, heading + 1));
    assert!(pty.vt.dim_at(2, heading + 3));
}

#[test]
fn a_bash_command_lands_on_the_terminal_coloured_and_keeps_its_lines() {
    let mut pty = Session::new(&coloured_command_script())
        .size(100, 30)
        .start();
    pty.type_text("run the coloured command");
    pty.send(key::ENTER);
    pty.until(|vt| vt.status().contains("WAITING") && vt.screen().contains("command complete"));

    let rows = pty.vt.rows();
    let heading = rows
        .iter()
        .position(|row| row.contains("bash printf"))
        .unwrap_or_else(|| panic!("no command heading:\n{rows:#?}"));
    // The text is the command's own: its first line after the tool name, each
    // later line under a gutter, the output below.
    let (_, first) = rows[heading].split_once("bash ").unwrap();
    assert_eq!(first, "printf 'coloured %s\\n' \"$HOME\" | cat");
    assert!(rows[heading].starts_with("  ❯ "), "{:?}", rows[heading]);
    assert_eq!(rows[heading + 1], "  │ cat <<'EOF'");
    assert_eq!(rows[heading + 2], "  │ heredoc body");
    assert_eq!(rows[heading + 3], "  │ EOF");
    assert!(rows[heading + 4].starts_with("  ⎿ coloured "), "{rows:#?}");

    // Columns, not bytes: the glyph before the command is wider in UTF-8.
    let column = |row: usize, needle: &str| {
        let at = rows[row].find(needle).unwrap();
        rows[row][..at].chars().count()
    };
    let fg = |row: usize, needle: &str| pty.vt.fg_at(column(row, needle), row);
    let name = fg(heading, "printf");
    let string = fg(heading, "'coloured");
    let operator = fg(heading, "| cat");
    let variable = fg(heading, "HOME");
    for (what, colour) in [
        ("command name", name),
        ("string", string),
        ("operator", operator),
        ("variable", variable),
    ] {
        assert!(colour.is_some(), "{what} is not coloured:\n{rows:#?}");
    }
    assert_ne!(name, string);
    assert_ne!(name, operator);
    // The tool name stays quiet, an argument keeps the terminal's colour.
    assert!(pty.vt.dim_at(column(heading, "bash"), heading));
    assert_eq!(pty.vt.fg_at(column(heading, "bash"), heading), None);
    // A later line is coloured as part of the same script, the gutter is not.
    assert_eq!(fg(heading + 1, "cat"), name);
    assert_eq!(fg(heading + 2, "heredoc body"), string);
    assert!(pty.vt.dim_at(2, heading + 1));
    assert_eq!(pty.vt.fg_at(2, heading + 1), None);
}

#[test]
fn plain_output_prints_a_bash_command_uncoloured() {
    let dir = Session::directory();
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("plain-script.json");
    std::fs::write(&script, bash_script(&[COLOURED_COMMAND, ONE_LINER])).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-session",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "-p",
            "run the coloured command",
        ])
        .env(bruh_core::mock::SCRIPT_ENV, &script)
        .env("HOME", &dir)
        // A daemon on this machine must not adopt the test's session.
        .env_remove("XDG_RUNTIME_DIR")
        .env("LANG", "C.UTF-8")
        .env("TERM", "xterm-256color")
        .env_remove("NO_COLOR")
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains(" bash "))
        .collect();
    assert_eq!(calls.len(), 2, "{stdout}");
    assert!(
        calls[0].contains(&COLOURED_COMMAND.replace('\n', " ")),
        "{:?}",
        calls[0]
    );
    // A long one-liner is printed raw, on one line, up to the plain cut.
    let prefix: String = ONE_LINER.chars().take(100).collect();
    assert!(calls[1].contains(&prefix), "{:?}", calls[1]);
    assert!(
        !stdout.contains("\x1b[38;"),
        "syntax colour in plain output: {stdout:?}"
    );
}

#[test]
fn plain_repl_prints_plugin_command_errors() {
    use std::io::Write as _;
    let dir = Session::directory();
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("plain-repl.json");
    std::fs::write(&script, r#"{"steps":[]}"#).unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-session",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
        ])
        .env(bruh_core::mock::SCRIPT_ENV, &script)
        .env("HOME", &dir)
        // A daemon on this machine must not adopt the test's session.
        .env_remove("XDG_RUNTIME_DIR")
        .env("LANG", "C.UTF-8")
        .current_dir(&dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b":goal resume\n:quit\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{}\n{stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        stderr.contains("no goal is set"),
        "expected plugin command error on stderr, got: {stderr:?}"
    );
}

#[test]
fn one_numbered_assistant_heading_survives_many_tool_rounds_and_rebuild() {
    let mut steps = Vec::new();
    for n in 0..5 {
        steps.push(serde_json::json!({
            "text": format!("checking phase {n}"),
            "calls": [{"id": format!("step-{n}"), "name": "sleep", "args": "{\"ms\":1}"}]
        }));
    }
    steps.push(serde_json::json!({"text": "all phases complete"}));
    let script = serde_json::json!({"steps": steps}).to_string();
    let mut pty = Session::new(&script)
        .size(160, 24)
        .resume(
            (0..58)
                .map(|n| bruh_core::Item::user(format!("old request {n}")))
                .collect(),
        )
        .start();
    pty.type_text("the current request");
    pty.send(key::ENTER);
    pty.until(|vt| vt.status().contains("WAITING") && vt.screen().contains("all phases complete"));
    let check = |vt: &harness::vt::Vt| {
        let text = vt.transcript().join("\n");
        assert_eq!(text.matches("BRUH · 59").count(), 1, "{text}");
        for n in 0..5 {
            assert_eq!(
                text.matches(&format!("checking phase {n}")).count(),
                1,
                "{text}"
            );
        }
    };
    check(&pty.vt);
    let clears = pty.vt.history_clears;
    pty.send(key::CTRL_L);
    pty.until(|vt| {
        vt.history_clears > clears
            && vt.status().contains("WAITING")
            && vt.screen().contains("all phases complete")
    });
    check(&pty.vt);
}

#[test]
fn human_turn_panels_and_assistant_sections_survive_tools_and_a_later_turn() {
    let script = r#"{"window":200000,"steps":[
        {"text":"Checking source.","calls":[{"id":"a","name":"sleep","args":"{\"ms\":100}"}],
         "usage":{"input":100,"output":2}},
        {"text":"First answer.","usage":{"input":200,"output":3}},
        {"text":"Second answer.","usage":{"input":300,"output":4}}]}"#;
    let mut pty = Session::new(script).size(100, 24).session().start();
    pty.type_text("first request");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|row| row.contains("done · 1 tool")));
    let first = pty.vt.transcript().join("\n");
    assert_eq!(first.matches("YOU · 1").count(), 1, "{first}");
    assert_eq!(first.matches("BRUH · 1").count(), 1, "{first}");
    assert_eq!(
        first.matches("2 steps · 300 new · 5 out").count(),
        1,
        "{first}"
    );
    assert_eq!(first.matches("step ·").count(), 2, "{first}");
    assert_eq!(first.matches("ttft").count(), 2, "{first}");
    assert_eq!(first.matches("tok/s").count(), 2, "{first}");
    pty.type_text("second request");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("1 step · 300 new · 4 out"))
    });
    let text = pty.vt.transcript().join("\n");
    assert_eq!(text.matches("YOU · 1").count(), 1, "{text}");
    assert_eq!(text.matches("YOU · 2").count(), 1, "{text}");
    assert_eq!(text.matches("BRUH · 2").count(), 1, "{text}");
    assert_eq!(text.matches("First answer.").count(), 1, "{text}");
    assert_eq!(text.matches("Second answer.").count(), 1, "{text}");
    assert_eq!(text.matches("done ·").count(), 2, "{text}");
    assert_eq!(text.matches("WAITING").count(), 1, "status leaked: {text}");
}

#[test]
fn configured_turn_backgrounds_cycle_fill_the_row_and_survive_rebuild() {
    use harness::vt::Background::Rgb;
    let script = r#"{"window":200000,"steps":[
        {"text":"Checking source.","calls":[{"id":"a","name":"sleep","args":"{\"ms\":1}"}]},
        {"text":"**Answer one** with `code`."},
        {"text":"Answer two."},
        {"text":"Answer three."}]}"#;
    let mut pty = Session::new(script).size(90, 64).config(
        "version: 1\npalette:\n  turns:\n    user: ['#000000', '#646464']\n    bruh: ['#781e1e', '#1e781e', '#1e1e78']\n"
    ).start();
    for turn in 1..=3 {
        pty.type_text(&format!("question {turn}"));
        pty.send(key::ENTER);
        pty.until(|vt| {
            vt.rows()
                .iter()
                .filter(|row| row.contains("done ·"))
                .count()
                == turn
        });
    }
    let check = |vt: &harness::vt::Vt| {
        let rows = vt.rows();
        let width = vt.size().0;
        for (needle, expected) in [
            ("YOU · 1", Rgb(0, 0, 0)),
            ("> question 1", Rgb(0, 0, 0)),
            ("YOU · 2", Rgb(100, 100, 100)),
            ("> question 2", Rgb(100, 100, 100)),
            ("YOU · 3", Rgb(0, 0, 0)),
            ("> question 3", Rgb(0, 0, 0)),
            ("BRUH · 1", Rgb(120, 30, 30)),
            ("Checking source.", Rgb(120, 30, 30)),
            ("sleep", Rgb(120, 30, 30)),
            ("slept", Rgb(120, 30, 30)),
            ("Answer one", Rgb(120, 30, 30)),
            ("done · 1 tool", Rgb(120, 30, 30)),
            ("BRUH · 2", Rgb(30, 120, 30)),
            ("Answer two.", Rgb(30, 120, 30)),
            ("BRUH · 3", Rgb(30, 30, 120)),
            ("Answer three.", Rgb(30, 30, 120)),
        ] {
            let matching: Vec<_> = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.contains(needle))
                .collect();
            assert!(!matching.is_empty(), "missing {needle}: {rows:?}");
            for (y, _) in matching {
                for x in 0..width {
                    assert_eq!(vt.bg_at(x, y), Some(expected), "{needle} at {x},{y}");
                }
            }
        }
        let answer = rows
            .iter()
            .position(|row| row.contains("Answer one"))
            .unwrap();
        assert!(vt.bold_at(0, answer), "emphasis lost");
        let code = rows[answer].find("code").unwrap();
        assert_eq!(vt.fg_at(code, answer), Some(2), "code's ANSI green lost");
        let prompt = vt.prompt().unwrap();
        assert!(
            rows[prompt - 1].contains("done ·"),
            "blank row after footer: {rows:?}"
        );
        for turn in [2, 3] {
            let user = rows
                .iter()
                .position(|row| row.contains(&format!("YOU · {turn}")))
                .unwrap();
            assert!(
                rows[user - 1].contains("done ·"),
                "blank row before user: {rows:?}"
            );
        }
        assert!(
            (0..width).all(|x| vt.bg_at(x, prompt).is_none()),
            "prompt background leaked"
        );
        assert!(
            (0..width).all(|x| vt.bg_at(x, prompt + 2).is_none()),
            "command line background leaked"
        );
    };
    check(&pty.vt);
    for width in [52, 115] {
        let clears = pty.vt.history_clears;
        pty.resize(width, 64);
        pty.until(|vt| {
            vt.history_clears > clears && vt.rows().iter().any(|row| row.contains("WAITING"))
        });
        check(&pty.vt);
    }
}

#[test]
fn empty_turn_pools_leave_both_roles_on_the_terminal_background() {
    let mut pty = Session::new(&says("Unshaded answer."))
        .size(60, 24)
        .config("version: 1\npalette:\n  turns:\n    user: []\n    bruh: []\n")
        .start();
    pty.type_text("question");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|row| row.contains("done ·")));
    let rows = pty.vt.rows();
    for needle in [
        "YOU · 1",
        "> question",
        "BRUH · 1",
        "Unshaded answer.",
        "done ·",
    ] {
        let y = rows.iter().position(|row| row.contains(needle)).unwrap();
        assert!((0..60).all(|x| pty.vt.bg_at(x, y).is_none()), "{needle}");
    }
}

/// Parallel requests are withheld until their own response arrives, then each
/// pair is printed immediately even when completion reverses request order.
#[test]
fn parallel_tool_requests_stay_attached_to_their_own_response() {
    let script = r#"{"window":200000,"steps":[
        {"calls":[
           {"id":"a","name":"sleep","args":"{\"ms\":400}"},
           {"id":"b","name":"sleep","args":"{\"ms\":10}"}],
         "usage":{"input":100,"output":10}},
        {"text":"Both done.","usage":{"input":200,"output":5}}]}"#;
    let mut pty = Session::new(script).size(60, 16).start();

    pty.type_text("sleep twice");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "Both done."));

    let seen = pty.vt.trimmed();
    let slow = seen.iter().position(|r| r.contains("slept 400ms")).unwrap();
    let fast = seen.iter().position(|r| r.contains("slept 10ms")).unwrap();

    let fast_call = seen
        .iter()
        .position(|row| row.starts_with("  • ") && row.ends_with(" sleep ms=10"))
        .unwrap();
    let slow_call = seen
        .iter()
        .position(|row| row.starts_with("  • ") && row.ends_with(" sleep ms=400"))
        .unwrap();
    assert_eq!(mask_timings(&seen[fast_call]), "  • <t> sleep ms=10");
    assert_eq!(mask_timings(&seen[slow_call]), "  • <t> sleep ms=400");
    assert!(
        fast_call < fast,
        "fast response lost its request:\n{seen:#?}"
    );
    assert!(
        fast < slow_call,
        "slow request split the fast pair:\n{seen:#?}"
    );
    assert!(
        slow_call < slow,
        "slow response lost its request:\n{seen:#?}"
    );
}

#[test]
fn a_parallel_batch_shows_inputs_and_each_output_as_it_arrives() {
    let script = r#"{"window":200000,"steps":[
        {"calls":[
           {"id":"a","name":"sleep","args":"{\"ms\":2000}"},
           {"id":"b","name":"sleep","args":"{\"ms\":10}"}],
         "usage":{"input":100,"output":10}},
        {"text":"done","usage":{"input":200,"output":5}}]}"#;
    let mut pty = Session::new(script).size(60, 16).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    // The short call has landed; the long one has not.
    pty.until_volatile(|vt| {
        vt.rows().iter().any(|r| r.contains("slept 10ms"))
            && vt.rows().iter().any(|r| r.contains("tools 1/2"))
    });

    let seen = pty.vt.trimmed();
    assert_eq!(
        seen.iter()
            .filter(|r| r.starts_with("  • ") && r.contains(" sleep ms="))
            .count(),
        1,
        "{seen:#?}"
    );
    assert!(
        !seen.iter().any(|r| r.contains("slept 2000ms")),
        "slow result arrived early:\n{seen:#?}"
    );
    assert!(seen.iter().any(|r| r.contains("tools 1/2")), "{seen:#?}");
    assert_eq!(
        seen.iter().filter(|row| row.contains('')).count(),
        1,
        "an old status line leaked into scrollback:\n{seen:#?}"
    );
}

/// Typed while a turn was running: queued, shown as queued, then delivered as
/// separate user items alongside the completed tool result.
#[test]
fn messages_typed_during_a_turn_join_the_next_model_request() {
    let script = r#"{"window":200000,"steps":[
        {"calls":[{"id":"a","name":"sleep","args":"{\"ms\":1500}"}],
         "usage":{"input":100,"output":10}},
        {"text":"handled both","usage":{"input":200,"output":5}}]}"#;
    let mut pty = Session::new(script).size(60, 20).start();

    pty.type_text("start");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("TOOLCLL") && row.contains(''))
    });

    pty.type_text("then this");
    pty.send(key::ENTER);
    pty.type_text("and this");
    pty.send(key::ENTER);
    pty.type_text("still typing");
    pty.until_volatile(|vt| vt.rows().iter().any(|r| r == "> still typing"));

    // Queued, indented past the prompt marker, above the prompt. At the tool
    // boundary both become durable user items before one next model request.
    let rows = pty.vt.trimmed();
    let first = rows
        .iter()
        .position(|r| r.contains("then this"))
        .unwrap_or_else(|| panic!("nothing queued:\n{rows:#?}"));
    assert_eq!(rows[first], "  ⇢ then this");
    assert_eq!(rows[first + 1], "  ⇢ and this");
    assert_eq!(rows[first + 2], "> still typing");

    pty.until(|vt| vt.rows().iter().any(|r| r == "handled both"));
    let seen = pty.vt.transcript();
    let find = |what: &str| {
        seen.iter()
            .position(|r| r == what)
            .unwrap_or_else(|| panic!("no {what:?} anywhere in:\n{seen:#?}"))
    };
    let (a, b, answer) = (
        find("> then this"),
        find("> and this"),
        find("handled both"),
    );
    assert!(a < b && b < answer, "{seen:#?}");
    // The one never submitted is still in the prompt.
    assert_eq!(pty.vt.typed(), "still typing");
}

/// The caret bug: writing to scrollback moves the terminal's cursor and leaves
/// it there, and with a frame budget nothing puts it back until the next frame.
/// It belongs in the prompt at all times.
#[test]
fn the_caret_stays_in_the_prompt_while_output_lands_above_it() {
    let script = r#"{"window":200000,"steps":[
        {"text":"Looking.","calls":[{"id":"a","name":"sleep","args":"{\"ms\":300}"}],
         "usage":{"input":100,"output":10}},
        {"text":"All done.","usage":{"input":200,"output":5}}]}"#;
    let mut pty = Session::new(script).size(60, 16).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "All done."));

    let prompt = pty.vt.prompt().unwrap();
    assert_eq!(
        caret(&pty),
        (2, prompt),
        "caret left the prompt\n--- screen ---\n{}",
        pty.vt.screen()
    );
}

#[test]
fn interrupting_a_running_tool_leaves_a_visible_cancelled_exchange() {
    let script = r#"{"window":200000,"steps":[
        {"calls":[{"id":"a","name":"sleep","args":"{\"ms\":5000}"}],
         "usage":{"input":100,"output":10}}]}"#;
    let mut pty = Session::new(script).size(60, 16).start();

    pty.type_text("start");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|r| r.contains("sleep ms=5000") && !r.starts_with('✘'))
    });
    pty.send(key::ESC);
    pty.until(|vt| {
        let rows = vt.rows();
        rows.iter().any(|r| r == "  ✘ sleep ms=5000")
            && rows.iter().any(|r| r.contains("interrupted by the user"))
    });
}

/// One interrupt leaves every correction in the core inbox, and the wake after
/// repair delivers all of them before one replacement request.
#[test]
fn one_interrupt_delivers_the_whole_queue() {
    let script = r#"{"window":200000,"steps":[
        {"calls":[{"id":"a","name":"sleep","args":"{\"ms\":5000}"}],
         "usage":{"input":100,"output":10}},
        {"text":"replacement done","delay_ms":2000,
         "usage":{"input":200,"output":5}}]}"#;
    let mut pty = Session::new(script).size(60, 16).start();

    pty.type_text("start");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|r| r.contains("sleep ") && !r.starts_with('•'))
    });
    pty.type_text("first correction");
    pty.send(key::ENTER);
    pty.type_text("second correction");
    pty.send(key::ENTER);
    pty.send(key::ESC);

    // Do not wait for the replacement answer: both distinct user items must
    // reach its request immediately.
    pty.until_within(Duration::from_millis(900), |vt| {
        let transcript = vt.transcript();
        transcript.iter().any(|row| row == "> first correction")
            && transcript.iter().any(|row| row == "> second correction")
            && !transcript
                .iter()
                .any(|row| row.contains("⇢ second correction"))
    });
}

#[test]
fn a_collected_background_result_is_shown_before_the_final_answer() {
    let script = r#"{"window":200000,"steps":[
        {"calls":[{"id":"bg","name":"sleep","args":"{\"ms\":250,\"background\":true}"}],
         "usage":{"input":100,"output":5}},
        {"calls":[{"id":"collect","name":"tasks","args":"{\"action\":\"collect\"}","future_id_from":"bg"}],
         "usage":{"input":200,"output":5}},
        {"text":"Verified the result.","usage":{"input":300,"output":5}}]}"#;
    let mut pty = Session::new(script).size(80, 18).start();

    pty.type_text("start and collect");
    pty.send(key::ENTER);
    pty.until(|vt| {
        let rows = vt.transcript();
        rows.iter().any(|row| row == "Verified the result.")
            && rows
                .iter()
                .any(|row| row.starts_with("  ⇣ task 1 sleep finished · "))
    });

    let rows = pty.vt.transcript();
    let completion = rows
        .iter()
        .position(|row| row.starts_with("  ⇣ task 1 sleep finished · "))
        .unwrap();
    let answer = rows
        .iter()
        .position(|row| row == "Verified the result.")
        .unwrap();
    assert!(
        completion < answer,
        "completion was held until after the answer:\n{rows:#?}"
    );
    let duration = rows[completion]
        .strip_prefix("  ⇣ task 1 sleep finished · ")
        .unwrap();
    assert!(
        rows.iter().any(
            |row| row.starts_with(&format!("  • {duration} tasks collect "))
                && row.rsplit_once(':').is_some_and(|(_, local)| local == "1")
        ),
        "collection lost the task duration: {rows:#?}"
    );
    assert!(
        rows.iter()
            .any(|row| row.trim() == format!("Task duration: {duration}")),
        "collection did not return duration text: {rows:#?}"
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.starts_with("  ⇣ task 1 "))
            .count(),
        1
    );
    assert!(
        !rows
            .iter()
            .any(|row| row.contains("Background task notification")),
        "an already-collected result sent a redundant notification:\n{rows:#?}"
    );
}

#[test]
fn a_completion_is_displayed_while_foreground_work_waits_for_its_result() {
    let script = r#"{"window":200000,"steps":[
        {"calls":[{"id":"bg","name":"sleep","args":"{\"ms\":100,\"background\":true}"}],
         "usage":{"input":100,"output":5}},
        {"calls":[{"id":"fg","name":"sleep","args":"{\"ms\":1200}"}]},
        {"calls":[{"id":"collect","name":"tasks","args":"{\"action\":\"collect\"}","future_id_from":"bg"}],
         "usage":{"input":200,"output":5}},
        {"text":"Both operations finished.","usage":{"input":300,"output":5}}]}"#;
    let mut pty = Session::new(script).size(80, 18).start();

    pty.type_text("work while it runs");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row.starts_with("  ⇣ task 1 sleep finished · "))
            && vt.status().contains("TOOLCLL")
    });
    let pending = pty.vt.transcript().join("\n");
    assert!(!pending.contains("slept 1200ms"), "{pending}");
    assert!(
        !pending.contains("> Background task notification."),
        "{pending}"
    );
    assert!(!pending.contains("input_pending"), "{pending}");

    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row == "Both operations finished.")
    });
    let rows = pty.vt.transcript();
    let completion = rows
        .iter()
        .position(|row| row.starts_with("  ⇣ task 1 sleep finished · "))
        .unwrap();
    let foreground = rows
        .iter()
        .position(|row| row.contains("slept 1200ms"))
        .unwrap();
    let notification = rows
        .iter()
        .position(|row| row.starts_with("> Background task notification."))
        .unwrap();
    let answer = rows
        .iter()
        .position(|row| row == "Both operations finished.")
        .unwrap();
    assert!(
        completion < foreground,
        "task display waited for foreground work:\n{rows:#?}"
    );
    assert!(
        completion < foreground && foreground < notification && notification < answer,
        "{rows:#?}"
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.starts_with("  ⇣ task 1 "))
            .count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.starts_with("> Background task notification."))
            .count(),
        1
    );
}

/// A deferred tool is allowed to outlive the turn that started it. Its end
/// wakes the idle frontend, which appends the runtime notification as a real
/// user turn and lets the model react without somebody prodding the prompt.
#[test]
fn a_background_completion_wakes_the_idle_agent() {
    let script = r#"{"window":200000,"steps":[
        {"calls":[{"id":"a","name":"sleep","args":"{\"ms\":1000,\"background\":true}"}],
         "usage":{"input":100,"output":5}},
        {"text":"started in the background","usage":{"input":200,"output":5}},
        {"text":"woke automatically","usage":{"input":300,"output":5}}]}"#;
    let mut pty = Session::new(script).size(70, 18).start();

    pty.type_text("start it");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row == "woke automatically")
    });

    let transcript = pty.vt.transcript();
    assert!(
        transcript
            .iter()
            .any(|row| row.starts_with("> Background task notification.")),
        "completion was not appended as a user turn:\n{transcript:#?}"
    );
    assert!(
        transcript.iter().any(|row| {
            row.contains(":1 (`sleep`) finished")
                && row
                    .trim()
                    .strip_prefix("- Task ")
                    .and_then(|rest| rest.split_once(':'))
                    .is_some_and(|(owner, _)| uuid::Uuid::parse_str(owner).is_ok())
        }),
        "notification did not identify the task:\n{transcript:#?}"
    );
}

/// Same rule, checked at the moment it used to break: mid-turn, between frames,
/// with something typed in the prompt so a stray caret is unmistakable.
#[test]
fn the_caret_tracks_the_prompt_as_the_region_moves_down_the_screen() {
    let script = r#"{"window":200000,"steps":[
        {"text":"one\ntwo\nthree\nfour\nfive","chunk":3,
         "calls":[{"id":"a","name":"sleep","args":"{\"ms\":250}"}],
         "usage":{"input":100,"output":10}},
        {"text":"end","usage":{"input":200,"output":5}}]}"#;
    let mut pty = Session::new(script).size(60, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|r| r.contains("sleep") && !r.starts_with('•'))
    });
    pty.type_text("queued while waiting");
    // Between frames: inside one the caret is wherever the paint left it.
    pty.until_volatile(|vt| {
        vt.sync_depth == 0 && vt.rows().iter().any(|r| r == "> queued while waiting")
    });

    let prompt = pty.vt.prompt().unwrap();
    assert_eq!(pty.vt.typed(), "queued while waiting");
    assert_eq!(caret(&pty), (2 + "queued while waiting".len(), prompt));
}

/// Every paint is wrapped in a synchronized update, and none is left open. An
/// unbalanced begin stops a terminal repainting entirely, which is not a bug
/// you find by looking — the screen simply freezes.
#[test]
fn no_synchronized_update_is_ever_left_open() {
    let script = r#"{"window":200000,"steps":[
        {"text":"chunky answer over several deltas","chunk":2,
         "calls":[{"id":"a","name":"sleep","args":"{\"ms\":50}"}],
         "usage":{"input":100,"output":10}},
        {"text":"done","usage":{"input":200,"output":5}}]}"#;
    let mut pty = Session::new(script).size(50, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "done"));

    assert_eq!(pty.vt.sync_depth, 0);
    assert!(
        pty.raw.windows(8).any(|w| w == b"\x1b[?2026h"),
        "nothing was painted atomically at all"
    );
}

/// Bracketed paste, autowrap and the redrawable prompt hint belong to the inline
/// UI only. Leaving them active changes how the shell behaves.
#[test]
fn the_modes_we_turn_on_are_turned_off_again_on_the_way_out() {
    let mut pty = Session::new(&says("bye")).size(50, 12).start();
    assert!(pty.vt.modes.contains(&2004), "bracketed paste was never on");
    assert!(!pty.vt.auto_wrap, "terminal autowrap was never disabled");
    let prompt = b"\x1b]133;A;k=s\x1b\\";
    assert!(pty.raw.windows(prompt.len()).any(|w| w == prompt));

    pty.send(key::CTRL_D);
    pty.until(|vt| !vt.modes.contains(&2004) && vt.auto_wrap);
    let end_prompt = b"\x1b]133;C\x1b\\";
    assert!(pty.raw.windows(end_prompt.len()).any(|w| w == end_prompt));
}

/// Reproduce the shell after `bruh` is killed, not a tool-result output cap.
/// SIGKILL cannot run NoAutoWrap's destructor; this documents the failure and
/// verifies the recovery rather than claiming the application can catch it.
#[test]
fn sigkill_leaves_long_shell_output_clipped_until_autowrap_is_reset() {
    use std::os::unix::process::ExitStatusExt;

    let url = concat!(
        "https://accounts.google.com/o/oauth2/auth?access_type=offline&client_id=",
        "offline-fixture.apps.googleusercontent.com&response_type=code&",
        "redirect_uri=http%3A%2F%2F127.0.0.1%2Foauth2%2Fcallback&state=fixtureZ"
    );
    for killed in [false, true] {
        let mut pty = Session::new(&says("unused")).size(80, 12).start();
        if killed {
            assert_eq!(pty.kill().signal(), Some(libc::SIGKILL));
            assert!(!pty.vt.auto_wrap, "SIGKILL unexpectedly restored autowrap");
        } else {
            pty.send(key::CTRL_D);
            pty.until(|vt| !vt.modes.contains(&2004) && vt.auto_wrap);
        }

        // Model the next shell command supplying the full URL to the SAME terminal.
        // Clearing cells and positioning the cursor do not reset DECAWM.
        pty.vt.feed(b"\x1b[2J\x1b[H");
        pty.vt.feed(url.as_bytes());
        if killed {
            assert_eq!(pty.vt.row(0), format!("{}Z", &url[..79]));
            assert!(pty.vt.rows()[1..].iter().all(String::is_empty));

            // `printf '\033[?7h'` repairs wrapping; no new URL is required.
            pty.vt.feed(b"\x1b[?7h\x1b[2J\x1b[H");
            pty.vt.feed(url.as_bytes());
        }
        assert_eq!(pty.vt.rows().join(""), url, "killed={killed}");
    }
}

/// Deltas split at three characters, so lines complete in the middle of one.
/// A renderer that only works when a delta ends at a newline works by luck.
#[test]
fn prose_streamed_in_ragged_pieces_still_lands_one_block_at_a_time() {
    // Three-character deltas cut markup and words in half. Blocks still land
    // whole, in order, exactly once.
    let script = r#"{"window":200000,"steps":[
        {"text":"alpha beta\n\ngamma delta\n\nepsilon","chunk":3,
         "usage":{"input":100,"output":10}}]}"#;
    let mut pty = Session::new(script).size(50, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "epsilon"));

    let seen = pty.vt.trimmed();
    let at = seen.iter().position(|r| r == "alpha beta").unwrap();
    assert_eq!(
        seen[at..]
            .iter()
            .filter(|r| !r.is_empty())
            .take(3)
            .collect::<Vec<_>>(),
        ["alpha beta", "gamma delta", "epsilon"]
    );
}

#[test]
fn a_paragraph_broken_over_lines_is_one_paragraph() {
    // Markdown, not lines: a single newline inside a paragraph is a space, and
    // the paragraph reflows to the terminal's width.
    let script = r#"{"window":200000,"steps":[
        {"text":"alpha beta\ngamma delta\nepsilon","chunk":3,
         "usage":{"input":100,"output":10}}]}"#;
    let mut pty = Session::new(script).size(50, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|r| r == "alpha beta gamma delta epsilon")
    });
}

#[test]
fn a_long_model_sentence_wraps_without_losing_its_end() {
    let answer = "sentence-alpha sentence-bravo sentence-charlie sentence-delta sentence-echo sentence-foxtrot";
    let mut pty = Session::new(&says(answer)).size(32, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row.contains("sentence-foxtrot"))
    });

    let seen = pty.vt.transcript();
    for word in answer.split_whitespace() {
        assert!(
            seen.iter().any(|row| row.contains(word)),
            "{word:?} was clipped from:\n{seen:#?}"
        );
    }
}

/// The aggregate footer contains a real clock, so only its duration is masked.
#[test]
fn the_turn_footer_says_what_the_work_cost() {
    let script = r#"{"window":200000,"steps":[
        {"text":"ok","usage":{"input":1234,"output":56}}]}"#;
    let mut pty = Session::new(script).size(60, 12).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r.contains("1.2k new")));

    let line = pty
        .vt
        .trimmed()
        .into_iter()
        .find(|r| r.contains("1.2k new"))
        .unwrap();
    assert_eq!(
        mask_timings(line.trim()),
        "done · 0 tools · <t> · 1 step · 1.2k new · 56 out"
    );
}

/// A frame the budget deferred has to be drawn by something, and events are not
/// it: they stop for as long as the provider takes to answer.
///
/// The symptom in the wild was a status bar reading `◑ tools` for fifteen
/// seconds after the tools had finished. The `Phase` event arrived — it landed
/// a millisecond behind the tool result, inside the frame budget, so the paint
/// was skipped and nothing came back to it. Nothing was missed; a frame was
/// dropped and never redelivered.
#[test]
fn a_frame_deferred_by_the_budget_is_still_drawn_when_events_stop() {
    let script = r#"{"window":200000,"steps":[
        {"calls":[{"id":"a","name":"sleep","args":"{\"ms\":10}"}],
         "usage":{"input":100,"output":10}},
        {"text":"finally","delay_ms":2500,"usage":{"input":200,"output":5}}]}"#;
    let mut pty = Session::new(script).size(60, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);

    // Well inside the 2.5s the provider takes: if the deferred frame is only
    // drawn by the next event, this is still saying `tools` when it times out.
    pty.until_within(Duration::from_millis(900), |vt| {
        vt.status().contains("PROVIDR")
    });
}

/// A fast result is committed while its slower sibling remains in flight.
#[test]
fn a_finished_call_is_shown_while_a_slow_sibling_runs() {
    let script = r#"{"window":200000,"steps":[
        {"calls":[
           {"id":"a","name":"sleep","args":"{\"ms\":2500}"},
           {"id":"b","name":"sleep","args":"{\"ms\":10}"}],
         "usage":{"input":100,"output":10}},
        {"text":"done","usage":{"input":200,"output":5}}]}"#;
    let mut pty = Session::new(script).size(60, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);

    pty.until_volatile_within(Duration::from_millis(900), |vt| {
        vt.rows().iter().any(|r| r.contains("slept 10ms"))
            && !vt.rows().iter().any(|r| r.contains("slept 2500ms"))
    });
}

/// Growing the region has to take its rows from somewhere, and once the
/// viewport has migrated to the bottom of the screen — which is where it spends
/// the whole session — the only rows above it are the conversation.
///
/// Taking them overwrites lines that were already committed, and nothing ever
/// redraws those: they are simply gone, from the screen and from the terminal's
/// scrollback both. A small terminal is what makes this reproducible; on a tall
/// one there is free space below the region and the bug hides.
#[test]
fn growing_the_region_scrolls_the_screen_rather_than_eating_the_transcript() {
    let script = r#"{"window":200000,"steps":[
        {"text":"alpha\n\nbravo\n\ncharlie\n\ndelta\n\necho\n\nfoxtrot","usage":{"input":100,"output":10}}]}"#;
    let mut pty = Session::new(script).size(40, 10).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "foxtrot"));

    // Now grow the prompt, which is what needs the rows.
    for word in ["one", "two", "three", "four"] {
        pty.send(key::CTRL_J);
        pty.type_text(word);
    }
    pty.until(|vt| vt.rows().iter().any(|r| r == "  four"));

    let seen = pty.vt.transcript();
    for word in ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"] {
        assert!(
            seen.iter().any(|r| r == word),
            "{word:?} was overwritten by the region growing:\n{seen:#?}"
        );
    }
    // And still in the order they were written.
    let at: Vec<usize> = ["alpha", "charlie", "foxtrot"]
        .iter()
        .map(|w| seen.iter().position(|r| r == w).unwrap())
        .collect();
    assert!(at[0] < at[1] && at[1] < at[2], "{seen:#?}");
}

#[test]
fn resizing_the_model_picker_rebases_the_restored_inline_frame() {
    let mut pty = Session::new(&says("unused")).size(60, 14).start();
    pty.type_text("draft");
    pty.until(|vt| vt.typed() == "draft");

    pty.send(key::CTRL_P);
    pty.until_volatile(|vt| vt.rows().iter().any(|row| row.contains("provider")));
    pty.resize(72, 22);
    pty.until_volatile(|vt| {
        vt.size() == (72, 22) && vt.rows().iter().any(|row| row.contains("provider"))
    });
    pty.send(key::ESC);
    pty.until(|vt| live_frame(vt) && vt.typed() == "draft");

    let rows = pty.vt.rows();
    assert_eq!(
        rows.iter().filter(|row| row.contains('')).count(),
        1,
        "{}",
        numbered(&rows)
    );
}

#[test]
fn resizing_an_alternate_screen_rebases_the_restored_inline_frame() {
    let mut pty = Session::new(&says("answer survives"))
        .size(60, 14)
        .kitty()
        .config("version: 1\nmcp:\n  docs:\n    stdio:\n      command: /bin/false\n")
        .start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.transcript().iter().any(|row| row == "answer survives"));
    pty.type_text("draft");
    pty.until(|vt| vt.typed() == "draft");

    pty.send(key::CTRL_M);
    pty.until_volatile(|vt| vt.rows().iter().any(|row| row.contains("Manage MCP")));
    pty.grow_below(24);
    pty.resize(70, 24);
    pty.until_volatile(|vt| {
        vt.size() == (70, 24) && vt.rows().iter().any(|row| row.contains("Manage MCP"))
    });
    pty.send(key::ESC);
    pty.until(|vt| vt.prompt().is_some());

    pty.send(key::CTRL_M);
    pty.until_volatile(|vt| vt.rows().iter().any(|row| row.contains("Manage MCP")));
    pty.resize(1, 1);
    pty.pump_for(Duration::from_millis(250));
    pty.resize(70, 24);
    pty.until_volatile(|vt| {
        vt.size() == (70, 24) && vt.rows().iter().any(|row| row.contains("Manage MCP"))
    });
    pty.send(key::ESC);
    pty.until(|vt| live_frame(vt) && vt.typed() == "draft");

    for (width, height) in [(44, 10), (90, 30), (18, 5), (70, 24)] {
        pty.send(key::CTRL_M);
        pty.until_volatile(|vt| vt.rows().iter().any(|row| row.contains("Manage MCP")));
        pty.resize(width, height);
        pty.until_volatile(|vt| {
            vt.size() == (width as usize, height as usize)
                && vt.rows().iter().any(|row| row.contains("Manage MCP"))
        });
        pty.send(key::ESC);
        pty.until(|vt| live_frame(vt) && vt.typed() == "draft" && vt.status().contains("WAITING"));
    }

    let rows = pty.vt.rows();
    assert!(live_frame(&pty.vt), "{}", numbered(&rows));
    assert_eq!(pty.vt.typed(), "draft", "{}", numbered(&rows));
    assert_eq!(
        rows.iter().filter(|row| row.contains('')).count(),
        1,
        "{}",
        numbered(&rows)
    );
    assert_eq!(
        pty.vt
            .transcript()
            .iter()
            .filter(|row| row.as_str() == "answer survives")
            .count(),
        1,
        "restoring the primary screen lost or duplicated its transcript"
    );
}

#[test]
fn ctrl_m_shows_configured_mcps_and_their_runtime_status() {
    let mut pty = Session::new(&says("noted"))
        .size(80, 12)
        .kitty()
        .config("version: 1\nmcp:\n  docs:\n    stdio:\n      command: docs-server\n")
        .start();

    pty.send(key::CTRL_M);
    pty.until_volatile(|vt| vt.rows().iter().any(|row| row.contains("Manage MCP")));
    let rows = pty.vt.rows();
    assert!(rows.iter().any(|row| row.contains("docs")), "{rows:#?}");
    assert!(
        rows.iter().any(|row| row.contains("DISCONNECTED")),
        "runtime status was not shown: {rows:#?}"
    );

    pty.send(key::ESC);
    pty.until_volatile(|vt| vt.prompt().is_some());
}

#[test]
fn ctrl_k_shows_available_and_loaded_skills_and_preserves_the_draft() {
    let mut pty = Session::new(&says("noted")).size(90, 24)
        .skill("---\nname: fixture\ndescription: Terminal fixture instructions.\n---\nRetain this exact fixture.\n").start();
    pty.type_text("draft stays here");
    pty.send(key::CTRL_K);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("1 available · 0 loaded"))
    });
    assert!(
        pty.vt
            .rows()
            .iter()
            .any(|row| row.contains("SKILL") && row.contains("STATUS"))
    );
    pty.send(key::CTRL_K);
    pty.until_volatile(|vt| {
        vt.prompt().is_some() && vt.rows().iter().any(|row| row.contains("draft stays here"))
    });
    pty.send(key::CTRL_U);
    pty.type_text(":skill fixture check this");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|row| row == "noted"));
    pty.send(key::CTRL_K);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("1 available · 1 loaded"))
    });
    assert!(
        pty.vt
            .rows()
            .iter()
            .any(|row| row.contains("fixture") && row.contains("LOADED"))
    );
    pty.resize(60, 18);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("1 available · 1 loaded"))
    });
    pty.send(key::ESC);
    pty.until_volatile(|vt| vt.prompt().is_some());
}

#[test]
fn skills_table_updates_open_without_losing_the_draft() {
    let mut pty = Session::new(&says("noted")).size(120, 24).start();
    pty.type_text("keep this draft");
    pty.send(key::CTRL_K);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("0 available · 0 loaded"))
    });
    let path = Session::directory().join(".claude/skills/live/SKILL.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "---\nname: live\ndescription: Original description.\n---\nFirst body.\n",
    )
    .unwrap();
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("live") && row.contains("AVAILABLE"))
    });
    assert!(
        pty.vt
            .rows()
            .iter()
            .any(|row| row.contains(".claude/skills/live/SKILL.md"))
    );
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("Original description."))
    });
    let replacement = path.with_extension("tmp");
    std::fs::write(&replacement, "---\nname: live\ndescription: Updated full description stays readable even on a narrow screen.\n---\nSecond body.\n").unwrap();
    std::fs::rename(replacement, &path).unwrap();
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("Updated full description"))
    });
    pty.resize(50, 18);
    pty.send(b"\x1b[F"); // End: the description is below the fold on a short screen.
    pty.until_volatile(|vt| vt.rows().iter().any(|row| row.contains("narrow screen.")));
    std::fs::remove_file(&path).unwrap();
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("0 available · 0 loaded"))
    });
    pty.send(key::ESC);
    pty.until_volatile(|vt| {
        vt.prompt().is_some() && vt.rows().iter().any(|row| row.contains("keep this draft"))
    });
}

#[test]
fn ctrl_s_opens_the_session_resume_picker_and_switches() {
    let mut pty = Session::new(&says("noted")).size(80, 12).session().start();
    // A fresh session is saved from its first conversation, not at launch.
    pty.type_text("hello");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "noted") && vt.prompt().is_some());

    pty.send(key::CTRL_S);
    pty.until_volatile(|vt| {
        vt.screen().contains("Resume session") && vt.rows().iter().any(|row| row.contains('❯'))
    });
    assert!(
        pty.vt.rows().iter().any(|row| row.contains(".jsonl")),
        "{:#?}",
        pty.vt.rows()
    );

    pty.resize(60, 20);
    pty.until_volatile(|vt| {
        vt.size() == (60, 20) && vt.rows().iter().any(|row| row.contains("Resume session"))
    });
    pty.send(key::ENTER);
    pty.until(|vt| {
        live_frame(vt)
            && vt.status().contains('')
            && vt
                .transcript()
                .iter()
                .any(|row| row.starts_with("session  ~/.bruh/sessions/") && row.ends_with(".jsonl"))
    });
}

/// Leaving is often the point at which you intend to come back, and by then the
/// path announced at startup has scrolled away.
#[test]
fn leaving_prints_a_resume_line_that_can_be_pasted_back() {
    let mut pty = Session::new(&says("noted")).size(80, 12).session().start();

    pty.type_text("remember this");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "noted"));

    pty.send(key::CTRL_D);
    // Backend selection can wrap even the --resume token across terminal rows.
    pty.until(|vt| vt.transcript().join("").contains("--resume /"));

    // Read off the byte stream rather than the grid: the command is longer
    // than the terminal is wide, so on screen it is two rows.
    let out = pty.written();
    let at = out.find("--resume /").unwrap();
    let line = &out[out[..at].rfind("/bruh ").unwrap()..];
    // A whole command, not a path. The provider and model are part of it
    // because history carries blobs that belong to one model, and resuming
    // under another drops every one of them as foreign.
    assert!(line.contains("--provider mock/default"), "{line}");
    assert!(line.contains("-m mock-1"), "{line}");
    assert!(line.contains("--storage sqlite-jsonl"), "{line}");
    assert!(line.contains("--resume /"), "not an absolute path: {line}");
    assert!(line.contains(".jsonl"), "{line}");
    assert!(!line.contains("resume:"), "{line}");
    assert!(!line.contains("\x1b"), "{line}");
}

/// And nothing to say when there is no session, or nothing in it.
#[test]
fn a_session_nobody_asked_for_is_not_offered() {
    let mut pty = Session::new(&says("hi")).size(80, 12).session().start();

    // Straight out, without a turn: nothing was said, so nothing is saved.
    pty.send(key::CTRL_D);
    pty.settle();

    let out = pty.written();
    assert!(
        !out.contains("--resume /"),
        "offered to resume an empty session:\n{:#?}",
        pty.vt.transcript()
    );
    // The startup line names the journal it would have been.
    let rows = pty.vt.transcript();
    let row = rows
        .iter()
        .find(|row| row.starts_with("│ session       ~/"))
        .expect("startup session line");
    let name = row.strip_prefix("│ session       ~/").unwrap();
    let path = Session::directory().join(name);
    assert!(!path.exists(), "an empty session left {}", path.display());
    let store = bruh_session_store::LocalStore::new(&Session::directory().join(".bruh")).unwrap();
    use bruh_core::session_store::SessionStore;
    assert!(store.metadata(&path).is_err(), "cataloged an empty session");
}

/// The region is borrowed, not kept. Leaving without giving it back strands a
/// dead prompt and a status bar for a program that has exited.
#[test]
fn leaving_takes_the_live_region_off_the_screen() {
    let mut pty = Session::new(&says("noted")).size(60, 12).start();

    pty.type_text("hello");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "noted"));
    assert!(pty.vt.status().contains(''), "no status bar to begin with");

    pty.send(key::CTRL_D);
    pty.until(|vt| !vt.rows().iter().any(|r| r.contains('')));

    // The conversation stays; only the borrowed rows go.
    let rows = pty.vt.rows();
    assert!(rows.iter().any(|r| r == "noted"), "{rows:#?}");
    assert!(rows.iter().any(|r| r == "> hello"), "{rows:#?}");
}

/// Editing a multi-line prompt must not walk the screen about.
///
/// The report was "shift-enter moves stuff around unpredictably": a gap opened
/// between the conversation and the prompt and grew with every second thought —
/// six rows, then fourteen, then seven. Growing and shrinking the region were
/// not inverses. Shrinking anchored the bottom edge, which marches the region
/// down a row at a time and leaves a band above it; growing then scrolled that
/// band up into the conversation, where it stayed.
///
/// A full screen is what makes it reproducible: with free rows below the region
/// there is nothing to march into and the bug hides.
#[test]
fn editing_a_multi_line_prompt_does_not_walk_the_screen_about() {
    let answer: String = (1..=30)
        .map(|i| format!("line {i:02} of the answer"))
        .collect::<Vec<_>>()
        .join("\\n\\n");
    let script = format!(
        r#"{{"window":200000,"steps":[{{"text":"{answer}","usage":{{"input":100,"output":10}}}}]}}"#
    );
    let mut pty = Session::new(&script).size(40, 12).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "line 30 of the answer"));
    pty.type_text("ok");
    pty.until(|vt| vt.typed() == "ok");

    // One cycle settles the region wherever growing has to leave it.
    let cycle = |pty: &mut harness::Pty| {
        for _ in 0..2 {
            pty.send(key::CTRL_J);
        }
        pty.until(|vt| vt.typed() == "ok");
        for _ in 0..2 {
            pty.send(key::BACKSPACE);
        }
        pty.until(|vt| vt.typed() == "ok");
    };
    cycle(&mut pty);
    let settled = pty.vt.rows();

    // Every cycle after that has to leave it exactly where it found it.
    for n in 2..=4 {
        cycle(&mut pty);
        assert_eq!(
            pty.vt.rows(),
            settled,
            "the screen moved on cycle {n}:\nsettled: {settled:#?}"
        );
    }
}

/// `passes` answers, each longer than any screen these tests use, so the
/// region has a full screen underneath it and nowhere free to walk into.
fn screenfuls(passes: usize) -> String {
    let steps: Vec<String> = (1..=passes)
        .map(|pass| {
            let answer: String = (1..=30)
                .map(|i| format!("pass {pass} line {i:02}"))
                .collect::<Vec<_>>()
                .join("\\n\\n");
            format!(r#"{{"text":"{answer}","usage":{{"input":100,"output":10}}}}"#)
        })
        .collect();
    format!(r#"{{"window":200000,"steps":[{}]}}"#, steps.join(","))
}

/// The status bar is the second-to-last row of the screen, or the test fails
/// saying where it went instead.
fn pinned(pty: &harness::Pty, what: &str) {
    if let Some(fault) = misplaced(&pty.vt) {
        panic!("{what}: {fault}");
    }
}

/// Rows the prompt no longer needs are held *above* it, so the prompt still
/// sits directly on top of the status bar however many are being held.
fn above_the_bar(pty: &harness::Pty) {
    let rows = pty.vt.rows();
    assert_eq!(
        pty.vt.prompt(),
        Some(rows.len() - 3),
        "the prompt is not directly above the status bar:\n{}",
        numbered(&rows)
    );
}

/// The report: "scrolling up, and if one msg was multiline input, the bottom
/// status bar moves — it should not".
///
/// Recalling the message grows the region, which is free: growing takes the
/// rows below and the screen scrolls, exactly as printing a line does. Going
/// back to the one-line draft is the other half, and it was not free. Rows
/// given back at the prompt come off the *bottom* — the region's top stays put
/// — so the bar climbed three rows and sat there, with three dead rows under
/// the command line, until the next line of output happened to arrive.
///
/// A full screen is what makes it reproducible: with free rows below the
/// region a shrink has somewhere to give them back to and the bug hides.
#[test]
fn returning_from_a_recalled_multi_line_message_leaves_the_status_bar_alone() {
    let mut pty = Session::new(&screenfuls(1)).size(40, 12).start();

    // A multi-line message, submitted, so history has one to recall.
    pty.type_text("one");
    pty.send(key::CTRL_J);
    pty.type_text("two");
    pty.send(key::CTRL_J);
    pty.type_text("three");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "pass 1 line 30"));
    pinned(&pty, "after the turn");

    // Up: all three rows come back, and the region grows into the screen.
    pty.send(key::UP);
    pty.until(|vt| vt.rows().iter().any(|r| r == "  three"));
    pinned(&pty, "after recalling the multi-line message");

    // Down: back to the empty draft, and two rows the prompt no longer needs.
    let at = pty.raw.len();
    pty.send(key::DOWN);
    pty.until(|vt| vt.typed().is_empty());
    pinned(&pty, "after returning to the draft");

    // Held, not given back: the spare rows are blank and above the prompt.
    let rows = pty.vt.rows();
    let prompt = pty.vt.prompt().unwrap();
    assert!(
        rows[prompt - 2..prompt].iter().all(|r| r.is_empty()),
        "the held rows are not blank above the prompt:\n{}",
        numbered(&rows)
    );
    // Relative paints clear and repaint atomically, but do not reserve any
    // rows or ask for a cursor position merely to hold the existing height.
    let paint = &pty.raw[at..];
    assert!(
        !paint.contains(&b'\n') && !paint.windows(4).any(|bytes| bytes == b"\x1b[6n"),
        "the region was re-reserved to give rows back: {:?}",
        String::from_utf8_lossy(paint)
    );

    // And the caret is in the prompt, not in the rows above it.
    pty.type_text("hi");
    pty.until(|vt| vt.typed() == "hi");
    assert_eq!(caret(&pty), (4, pty.vt.prompt().unwrap()));
}

/// Every step of the way through a history of unequal heights.
#[test]
fn cycling_through_history_never_moves_the_status_bar() {
    let mut pty = Session::new(&screenfuls(4)).size(40, 14).start();

    // Fill the screen, then leave three entries of three different heights.
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "pass 1 line 30"));
    for (pass, lines) in [(2, 4usize), (3, 1), (4, 7)] {
        for i in 0..lines {
            if i > 0 {
                pty.send(key::CTRL_J);
            }
            pty.type_text(&format!("entry {lines} row {i}"));
        }
        pty.send(key::ENTER);
        pty.until(|vt| {
            vt.rows()
                .iter()
                .any(|r| *r == format!("pass {pass} line 30"))
        });
        pinned(&pty, &format!("after submitting a {lines}-line message"));
    }

    // Up to the oldest and down to the draft again, twice, checking every key.
    for round in 1..=2 {
        for (n, keys) in [("up", key::UP), ("down", key::DOWN)] {
            for i in 0..6 {
                pty.send(keys);
                pty.settle();
                pinned(&pty, &format!("round {round}, {n} number {i}"));
            }
        }
        // Back at the draft, which is empty: nothing was left behind.
        assert_eq!(pty.vt.typed(), "", "round {round}:\n{}", pty.vt.screen());
    }
}

/// The other half of the rule: rows are given back only as fast as the lines
/// arriving above the region can push it back down.
///
/// Clearing a pasted paragraph leaves the region holding eight rows. The next
/// turn emits its answer one line at a time, and each line may take exactly one
/// row back. Handing all eight to the first line moves the bar up seven rows —
/// the same bug, one keystroke later.
#[test]
fn a_turn_reclaims_the_rows_a_cleared_paragraph_held() {
    let mut pty = Session::new(&screenfuls(2)).size(40, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "pass 1 line 30"));

    let tall = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight";
    pty.send(&key::paste(tall));
    pty.until(|vt| vt.rows().iter().any(|r| r == "  eight"));
    pinned(&pty, "with the paragraph pasted");

    pty.send(key::CTRL_U);
    pty.until(|vt| vt.typed().is_empty());
    pinned(&pty, "with the paragraph cleared");
    above_the_bar(&pty);

    // And now a whole turn's worth of output arrives on top of the held rows.
    pty.type_text("again");
    pty.send(key::ENTER);
    let faults = watch(&mut pty, |vt| {
        vt.rows().iter().any(|r| r == "pass 2 line 30")
    });
    assert!(
        faults.is_empty(),
        "the region walked while the held rows were being paid for:\n{}",
        faults.join("\n")
    );
    // The transcript is intact: every line of both answers, once, in order.
    let seen: Vec<String> = pty
        .vt
        .transcript()
        .into_iter()
        .filter(|r| r.starts_with("pass "))
        .collect();
    let want: Vec<String> = (1..=2)
        .flat_map(|pass| (1..=30).map(move |i| format!("pass {pass} line {i:02}")))
        .collect();
    assert_eq!(seen, want);
}

/// One line of output may take back exactly one row, and a real terminal shows
/// the difference.
///
/// The region holds eight rows after a pasted paragraph is cleared. A turn that
/// emits half a dozen lines and then waits — the model thinking, a tool
/// sleeping — is a screen a person looks at, and handing all eight rows to the
/// first emitted line leaves the bar sitting seven rows up for as long as the
/// waiting lasts.
#[test]
fn a_single_line_of_output_does_not_reclaim_every_held_row() {
    let script = r#"{"window":200000,"steps":[
        {"text":"Right.","usage":{"input":100,"output":10},
         "calls":[{"id":"a","name":"sleep","args":"{\"ms\":60}"}]},
        {"text":"Done.","delay_ms":1200,"usage":{"input":200,"output":20}}]}"#;
    let mut pty = Session::new(script).size(40, 14).start();

    pty.send(&key::paste("1\n2\n3\n4\n5\n6\n7\n8\n9"));
    pty.until(|vt| vt.rows().iter().any(|r| r == "  9"));
    pty.send(key::CTRL_U);
    pty.until(|vt| vt.typed().is_empty());
    pinned(&pty, "with the paragraph cleared");
    above_the_bar(&pty);

    pty.type_text("go");
    pty.send(key::ENTER);
    let faults = watch(&mut pty, |vt| vt.rows().iter().any(|r| r.contains("Done.")));
    assert!(
        faults.is_empty(),
        "the region gave back rows nothing had paid for:\n{}",
        faults.join("\n")
    );
}

/// The whole rule, on a real terminal, under a sequence nobody would write by
/// hand.
///
/// Sixty-odd edits — typing, newlines, backspaces, kills, history, pastes,
/// submissions and terminal resizes — in a fixed pseudo-random order, with the
/// invariant checked on every settled frame. The answers alternate between two
/// lines and twenty, so both a turn too small to pay off the held rows and one
/// far larger than them land on a region that is holding some. A fixed seed, so
/// a failure is a bug report and not a mood.
#[test]
fn no_sequence_of_edits_turns_and_resizes_detaches_or_duplicates_the_live_frame() {
    let steps: Vec<String> = (1..=8)
        .map(|i| {
            let answer = if i % 2 == 0 {
                (1..=20)
                    .map(|line| format!("answer {i} line {line:02}"))
                    .collect::<Vec<_>>()
                    .join("\\n\\n")
            } else {
                format!("answer {i} over two lines\\nand a second one")
            };
            format!(r#"{{"text":"{answer}","usage":{{"input":100,"output":10}}}}"#)
        })
        .collect();
    let script = format!(r#"{{"window":200000,"steps":[{}]}}"#, steps.join(","));
    let mut pty = Session::new(&script).size(44, 14).start();

    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut roll = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };

    let mut log: Vec<String> = Vec::new();
    let mut turns = 0;
    for step in 0..64 {
        let what = match roll(9) {
            0 => {
                pty.send(key::CTRL_J);
                "newline".to_string()
            }
            1 => {
                let n = 1 + roll(6) as usize;
                pty.send(&vec![key::BACKSPACE[0]; n]);
                format!("backspace x{n}")
            }
            2 => {
                pty.send(key::CTRL_U);
                "kill to start".to_string()
            }
            3 => {
                pty.send(key::UP);
                "up".to_string()
            }
            4 => {
                pty.send(key::DOWN);
                "down".to_string()
            }
            5 => {
                pty.send(&key::paste("pasted\nover\nfour\nlines"));
                "paste".to_string()
            }
            6 if turns < 6 => {
                pty.type_text("go");
                pty.send(key::ENTER);
                turns += 1;
                format!("submit ({turns})")
            }
            7 => {
                let (cols, rows) = [(44u16, 14u16), (34, 18), (60, 10), (44, 9)][roll(4) as usize];
                pty.resize_repainted(cols, rows);
                format!("resize to {cols}x{rows}")
            }
            _ => {
                let text = "some more words to type at the prompt ";
                pty.type_text(&text[..1 + roll(text.len() as u64 - 1) as usize]);
                "type".to_string()
            }
        };
        pty.settle();
        log.push(format!("{step:>3}  {what}"));
        assert!(
            live_frame(&pty.vt),
            "{}\n--- after ---\n{}",
            numbered(&pty.vt.rows()),
            log.join("\n")
        );
        // Whatever the region is holding, the caret stays above the status
        // bar: held rows go above the prompt, never over it.
        let rows = pty.vt.rows().len();
        assert!(
            pty.vt.cy + 2 < rows,
            "the caret is on the status bar or below it: ({}, {})\n{}\n--- after ---\n{}",
            pty.vt.cx,
            pty.vt.cy,
            numbered(&pty.vt.rows()),
            log.join("\n")
        );
    }
}

/// A colon command collapses a wrapped prompt to a single row and moves editing
/// to the command line, which is the largest shrink a keystroke can ask for.
#[test]
fn opening_a_colon_command_from_a_wrapped_prompt_keeps_the_bar_pinned() {
    let mut pty = Session::new(&screenfuls(1)).size(40, 12).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "pass 1 line 30"));

    // One logical line, three rows of it.
    pty.type_text("quit while I think about how much of this actually needs doing");
    pty.until(|vt| vt.rows().iter().any(|r| r.contains("needs doing")));
    pinned(&pty, "with a wrapped prompt");

    // A colon at the head of it hands the whole line to the command line.
    pty.send(key::CTRL_A);
    pty.type_text(":");
    pty.until(|vt| vt.rows().last().is_some_and(|r| r.starts_with(":quit")));
    pinned(&pty, "with the command line open");

    // And out again.
    pty.send(key::ESC);
    pty.until(|vt| vt.typed().is_empty() && vt.rows().last().is_some_and(|r| r.is_empty()));
    pinned(&pty, "after leaving command mode");
}

/// Held rows are not a size the region keeps across a resize: recovery lays
/// out a fresh frame at the terminal's existing origin, without shifting history.
#[test]
fn resizing_while_the_region_holds_rows_keeps_one_attached_frame() {
    let mut pty = Session::new(&screenfuls(1)).size(40, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "pass 1 line 30"));

    pty.send(&key::paste("one\ntwo\nthree\nfour\nfive"));
    pty.until(|vt| vt.rows().iter().any(|r| r == "  five"));
    pty.send(key::CTRL_U);
    pty.until(|vt| vt.typed().is_empty());
    pinned(&pty, "holding five rows");

    for (cols, rows) in [(40, 10), (30, 18), (52, 12), (40, 14)] {
        pty.resize(cols, rows);
        // A frame drawn for the previous size also has a prompt, and a loaded
        // machine may answer SIGWINCH after the harness's quiet window; wait
        // for the redraw itself. A duplicated frame never satisfies this.
        pty.until(|vt| {
            vt.prompt().is_some() && vt.size() == (cols as usize, rows as usize) && live_frame(vt)
        });
        assert_eq!(pty.vt.typed(), "", "the prompt lost its content");
    }
}

/// A screen with barely any room, where the region's ceiling is the screen
/// rather than `LIVE_MAX` and every row is contested.
#[test]
fn a_tall_prompt_on_a_tiny_screen_holds_its_rows_without_moving_the_bar() {
    let mut pty = Session::new(&screenfuls(1)).size(32, 8).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    // Wrapped usage metadata can push the answer's last row into scrollback.
    pty.until(|vt| {
        vt.transcript().iter().any(|r| r == "pass 1 line 30")
            && vt.rows().iter().any(|r| r.contains("done ·"))
            && vt.status().contains("WAITING")
    });
    pinned(&pty, "after the turn");

    // More rows than the region may ever have, so the prompt scrolls inside it.
    pty.send(&key::paste("a1\nb2\nc3\nd4\ne5\nf6\ng7\nh8\ni9\nj10"));
    pty.until(|vt| vt.rows().iter().any(|r| r.contains("j10")));
    pinned(&pty, "with ten rows typed on an eight-row screen");

    for _ in 0..3 {
        pty.send(key::CTRL_U);
        pty.until(|vt| vt.typed().is_empty());
        pinned(&pty, "cleared");
        pty.send(&key::paste("a1\nb2\nc3\nd4\ne5\nf6\ng7\nh8\ni9\nj10"));
        pty.until(|vt| vt.rows().iter().any(|r| r.contains("j10")));
        pinned(&pty, "typed again");
    }
}

/// After the terminal changes shape, the region belongs at the bottom of it.
#[test]
fn a_resize_leaves_the_region_at_the_bottom_of_the_new_screen() {
    let answer: String = (1..=30)
        .map(|i| format!("line {i:02} of the answer"))
        .collect::<Vec<_>>()
        .join("\\n\\n");
    let script = format!(
        r#"{{"window":200000,"steps":[{{"text":"{answer}","usage":{{"input":100,"output":10}}}}]}}"#
    );
    let mut pty = Session::new(&script).size(50, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "line 30 of the answer"));
    pty.type_text("unsent draft");
    pty.until(|vt| vt.typed() == "unsent draft");

    for (cols, rows) in [(50u16, 20u16), (40, 10), (70, 16)] {
        pty.resize(cols, rows);
        pty.until(|vt| {
            vt.size() == (cols as usize, rows as usize)
                && vt.prompt() == Some(rows as usize - 3)
                && vt.rows()[rows as usize - 2].contains('')
        });

        let seen = pty.vt.rows();
        let statuses: Vec<usize> = seen
            .iter()
            .enumerate()
            .filter_map(|(i, row)| row.contains('').then_some(i))
            .collect();
        assert_eq!(
            statuses.len(),
            1,
            "stale status bar after resize to {cols}x{rows}:\n{seen:#?}"
        );
        assert_eq!(
            statuses[0],
            rows as usize - 2,
            "the region is not against the bottom at {cols}x{rows}:\n{seen:#?}"
        );
        assert_eq!(seen[rows as usize - 1], "", "command line is not last");
        assert_eq!(
            pty.vt.typed(),
            "unsent draft",
            "resize to {cols}x{rows} lost the input buffer"
        );

        let transcript = pty.vt.transcript();
        for i in 1..=30 {
            let line = format!("line {i:02} of the answer");
            assert_eq!(
                transcript.iter().filter(|row| *row == &line).count(),
                1,
                "resize to {cols}x{rows} erased or duplicated {line}:\n{transcript:#?}"
            );
        }
    }
}

/// Reflow can move the editor caret within the old tail, rather than merely
/// moving every live row together. Its old row offset no longer locates the
/// origin; the terminal's saved position must do that independently.
#[test]
fn a_reflowed_caret_does_not_strand_the_old_prompt() {
    let mut pty = Session::new(&says("unused"))
        .resume(vec![bruh_core::Item::assistant("preserve this answer")])
        .size(70, 20)
        .start();
    pty.type_text("unsent draft");
    pty.until(|vt| vt.typed() == "unsent draft");
    pty.stop();
    pty.pump_for(Duration::from_millis(30));
    pty.resize(30, 20);
    // The small emulator does not reflow individual live rows. Move just the
    // caret to model its divergence from the origin, as real Foot does.
    pty.vt.cy += 2;
    pty.vt.cx = 0;
    pty.resume();
    pty.until(|vt| vt.typed() == "unsent draft" && vt.status().contains("WAITING"));
    let transcript = pty.vt.transcript().join("\n");
    assert_eq!(
        transcript.matches("unsent draft").count(),
        1,
        "{transcript}"
    );
    assert_eq!(
        transcript.matches("preserve this answer").count(),
        1,
        "{transcript}"
    );
}

/// Foot's reverse scroll erases history just above the visible grid. Neither
/// recovery nor insertion should reverse-scroll to force bottom alignment.
#[test]
fn growing_below_and_inserting_preserve_the_scrollback_ring() {
    let items = (0..80)
        .map(|i| bruh_core::Item::assistant(format!("checkpoint-{i:03}")))
        .collect();
    let mut pty = Session::new(&says("completed marker"))
        .size(60, 20)
        .resume(items)
        .start();
    pty.vt.scrollback_ring = true;

    let check = |pty: &harness::Pty| {
        let transcript = pty.vt.transcript().join("\n");
        for i in 0..80 {
            let marker = format!("checkpoint-{i:03}");
            assert_eq!(
                transcript.matches(&marker).count(),
                1,
                "{marker}:\n{transcript}"
            );
        }
        assert!(live_frame(&pty.vt), "{}", numbered(&pty.vt.rows()));
        assert_eq!(
            pty.vt.rows().iter().filter(|row| row.contains('')).count(),
            1
        );
    };
    check(&pty);
    for height in [21, 40, 55] {
        pty.grow_below(height);
        pty.until(live_frame);
        check(&pty);
    }

    // Grow and clear a multi-line draft, then let new output pay off the held
    // rows. This exercises relative insertion, not just rebase.
    pty.send(&key::paste("one\ntwo\nthree\nfour\nfive"));
    pty.until(|vt| vt.rows().iter().any(|row| row == "  five"));
    pty.send(key::CTRL_U);
    pty.until(|vt| vt.typed().is_empty());
    pty.type_text("continue");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.transcript().iter().any(|row| row == "completed marker")
            && vt.status().contains("WAITING")
    });
    check(&pty);
}

/// A terminal may add newly gained rows below the old grid. Moving the live
/// frame to the new bottom would depend on stale coordinates. Leave it attached
/// to the last tool result, without opening a blank band above the prompt.
#[test]
fn growing_downward_keeps_the_transcript_attached_to_the_live_region() {
    let content = (1..=20)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let script = format!(
        r#"{{"window":200000,"steps":[
            {{"calls":[{{"id":"a","name":"write","args":{}}}],
             "usage":{{"input":100,"output":10}}}},
            {{"text":"done","delay_ms":60000,"usage":{{"input":200,"output":5}}}}]}}"#,
        serde_json::to_string(&format!(
            r#"{{"path":"grown.txt","content":{}}}"#,
            serde_json::to_string(&content).unwrap()
        ))
        .unwrap()
    );
    // The answer is held far longer than the test runs: it must still be
    // pending, whatever the load, when the terminal grows.
    let mut pty = Session::new(&script).size(50, 20).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile_within(Duration::from_secs(20), |vt| {
        vt.rows().iter().any(|row| row.ends_with("line 20"))
    });

    pty.grow_below(40);
    pty.until_volatile_within(Duration::from_secs(20), |vt| {
        vt.size() == (50, 40) && live_frame(vt)
    });

    let rows = pty.vt.rows();
    let last_result = rows
        .iter()
        .position(|row| row.ends_with("line 20"))
        .unwrap_or_else(|| panic!("last write row vanished:\n{}", numbered(&rows)));
    assert_eq!(
        last_result,
        pty.vt.prompt().unwrap() - 1,
        "resize opened a blank band above the live region:\n{}",
        numbered(&rows)
    );
}

/// A terminal may also discard unused rows below the cursor when it shrinks.
/// Rebasing must consume them without clearing the transcript above, and a
/// prompt that grew and shrank again beforehand is the state that used to make
/// the frame hardest to find.
#[test]
fn shrinking_from_below_after_a_prompt_shrink_keeps_the_transcript_attached() {
    let answer = "transcript survives a bottom-preserving shrink";
    let draft = format!("{}END", "word ".repeat(35));
    let mut pty = Session::new(&says(answer)).size(50, 20).start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.transcript().iter().any(|row| row == answer));

    pty.type_text(&draft);
    pty.until(|vt| vt.rows().iter().any(|row| row.ends_with("END")));
    pty.send(&vec![key::BACKSPACE[0]; draft.len()]);
    pty.until(|vt| vt.typed().is_empty() && vt.status().contains(''));

    pty.shrink_below(14);
    pty.until(|vt| vt.size() == (50, 14) && vt.prompt() == Some(11) && vt.status().contains(''));
    let transcript = pty.vt.transcript();
    assert_eq!(
        transcript
            .iter()
            .filter(|row| row.as_str() == answer)
            .count(),
        1,
        "{}",
        numbered(&pty.vt.rows())
    );
}

/// Foot reports a saved origin above the shrunken viewport at the bottom row.
/// A tall but mostly blank held frame makes this happen without any live text
/// actually leaving the screen. Rebuilding at that report commits the old bar.
#[test]
fn height_shrink_past_a_held_frame_never_commits_foot_live_rows() {
    let items = (0..80)
        .map(|i| bruh_core::Item::assistant(format!("checkpoint-{i:03}")))
        .collect();
    let mut pty = Session::new(&says("after height shrink"))
        .config("tui:\n  resize-scrollback: preserve\n")
        .term("foot")
        .size(80, 30)
        .resume(items)
        .start();
    pty.vt.scrollback_ring = true;
    pty.vt.resize_clamp_to_bottom = true;

    for height in [8, 6, 4] {
        pty.resize(80, 30);
        let prompt = pty.vt.prompt();
        // Recovery keeps the terminal's origin instead of moving transcript
        // downward to force the shorter frame back against the bottom.
        pty.until(|vt| vt.prompt() == prompt);
        let expanded = (0..12)
            .map(|i| format!("expanded-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        pty.send(&key::paste(&expanded));
        pty.until(|vt| vt.screen().contains("expanded-11"));
        pty.send(key::CTRL_C);
        pty.type_text("kept draft");
        pty.until(|vt| vt.typed() == "kept draft");
        pty.resize(80, height);
        // The clipped origin is recovered at row zero; the short replacement
        // stays there rather than copying the visible prefix down the screen.
        pty.until(|vt| vt.prompt() == Some(0) && vt.typed() == "kept draft");
        let transcript = pty.vt.transcript().join("\n");
        assert_eq!(transcript.matches("WAITING").count(), 1, "{transcript}");
        assert_eq!(
            transcript.matches("> kept draft").count(),
            1,
            "{transcript}"
        );
        for i in 0..80 {
            assert_eq!(transcript.matches(&format!("checkpoint-{i:03}")).count(), 1);
        }
        pty.send(key::CTRL_C);
    }
    pty.type_text("continue");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row == "after height shrink")
    });
    assert_eq!(pty.vt.transcript().join("\n").matches("WAITING").count(), 1);
}

/// Resize handling is stateful: a fix that survives one vertical grow can
/// still drift, duplicate rows, or consume the input after several different
/// terminal behaviours in succession.
#[test]
fn mixed_resize_storm_preserves_the_frame_and_transcript() {
    let content = (1..=20)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let script = format!(
        r#"{{"window":200000,"steps":[
            {{"calls":[{{"id":"a","name":"write","args":{}}}],
             "usage":{{"input":100,"output":10}}}},
            {{"text":"done","delay_ms":5000,"usage":{{"input":200,"output":5}}}}]}}"#,
        serde_json::to_string(&format!(
            r#"{{"path":"storm.txt","content":{}}}"#,
            serde_json::to_string(&content).unwrap()
        ))
        .unwrap()
    );
    let mut pty = Session::new(&script).size(42, 18).start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile_within(Duration::from_millis(900), |vt| {
        vt.rows().iter().any(|row| row.ends_with("line 20"))
    });
    pty.type_text("draft");
    pty.until_volatile_within(Duration::from_millis(900), |vt| vt.typed() == "draft");

    let assert_frame = |pty: &harness::Pty, width: usize, height: usize| {
        let rows = pty.vt.rows();
        assert_eq!(pty.vt.size(), (width, height));
        assert!(live_frame(&pty.vt), "{}", numbered(&rows));
        assert_eq!(pty.vt.typed(), "draft", "{}", numbered(&rows));
        assert_eq!(
            rows.iter().filter(|row| row.contains("PROVIDR")).count(),
            1,
            "{}",
            numbered(&rows)
        );
        assert!(
            !rows[pty.vt.prompt().unwrap() - 1].is_empty(),
            "blank band above the live frame:\n{}",
            numbered(&rows)
        );
        let transcript = pty.vt.transcript();
        for line in (1..=12).chain(17..=20) {
            let marker = format!("line {line}");
            assert_eq!(
                transcript
                    .iter()
                    .filter(|row| row.ends_with(&marker))
                    .count(),
                1,
                "{marker:?} was lost or duplicated:\n{}",
                numbered(&rows)
            );
        }
    };
    let wait = |pty: &mut harness::Pty, width: usize, height: usize| {
        pty.until_volatile_within(Duration::from_millis(900), |vt| {
            vt.size() == (width, height) && live_frame(vt) && vt.typed() == "draft"
        });
    };

    // New rows below, cursor-anchored vertical changes, and horizontal width
    // changes all happen in real terminals. Tail reflow has its own focused
    // case below because that emulator operation requires blank destination rows.
    pty.grow_below(30);
    wait(&mut pty, 42, 30);
    assert_frame(&pty, 42, 30);

    pty.resize(26, 12);
    wait(&mut pty, 26, 12);
    assert_frame(&pty, 26, 12);

    pty.grow_below(24);
    wait(&mut pty, 26, 24);
    assert_frame(&pty, 26, 24);

    pty.resize(52, 24);
    wait(&mut pty, 52, 24);
    assert_frame(&pty, 52, 24);

    pty.resize(32, 14);
    wait(&mut pty, 32, 14);
    assert_frame(&pty, 32, 14);

    // Window managers send a burst of SIGWINCH events while an edge is being
    // dragged. Let all four shape changes land before the frontend can answer
    // even the first one; stale cursor reports must not rebase a later frame.
    pty.resize(32, 28);
    pty.resize(48, 22);
    pty.resize(48, 31);
    pty.resize(38, 18);
    wait(&mut pty, 38, 18);
    assert_frame(&pty, 38, 18);
}

/// Prompt wrapping is recalculated at every width, including its caret row;
/// resizing must not drop words or leave the caret at an old wrap boundary.
#[test]
fn a_long_prompt_survives_repeated_width_and_height_changes() {
    let draft = "one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen";
    let mut pty = Session::new(&says("answer")).size(70, 20).start();
    pty.type_text(draft);

    let assert_prompt = |pty: &harness::Pty, width: usize, height: usize| {
        let rows = pty.vt.rows();
        let prompt = pty
            .vt
            .prompt()
            .unwrap_or_else(|| panic!("{}", numbered(&rows)));
        let status = rows
            .iter()
            .position(|row| row.contains(''))
            .unwrap_or_else(|| panic!("{}", numbered(&rows)));
        assert!(live_frame(&pty.vt), "{}", numbered(&rows));
        let shown = rows[prompt..status]
            .iter()
            .map(|row| row.trim_start_matches(['>', ' ']))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            shown.split_whitespace().collect::<Vec<_>>(),
            draft.split_whitespace().collect::<Vec<_>>(),
            "prompt changed at {width}x{height}:\n{}",
            numbered(&rows)
        );
        assert_eq!(caret(pty), (rows[status - 1].len(), status - 1));
    };
    let wait = |pty: &mut harness::Pty, width: usize, height: usize| {
        pty.until(|vt| {
            vt.size() == (width, height)
                && live_frame(vt)
                && vt.rows().iter().any(|row| row.contains("eighteen"))
        });
    };

    wait(&mut pty, 70, 20);
    assert_prompt(&pty, 70, 20);
    pty.resize(24, 20);
    wait(&mut pty, 24, 20);
    assert_prompt(&pty, 24, 20);
    pty.grow_below(30);
    wait(&mut pty, 24, 30);
    assert_prompt(&pty, 24, 30);
    pty.resize(90, 16);
    wait(&mut pty, 90, 16);
    assert_prompt(&pty, 90, 16);
    pty.resize(31, 22);
    wait(&mut pty, 31, 22);
    assert_prompt(&pty, 31, 22);
}

/// Widening changes the draft's new layout, not the physical rows already on
/// screen. Locate and erase all of those old rows before painting the short
/// prompt, without clearing the transcript immediately above it.
#[test]
fn widening_a_wrapped_prompt_leaves_no_old_prompt_rows() {
    let marker = "transcript-anchor";
    let draft = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima";
    let mut pty = Session::new(&says(marker)).size(24, 20).start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.transcript().iter().any(|row| row == marker));
    pty.send(&key::paste(draft));
    pty.until(|vt| vt.rows().iter().any(|row| row.ends_with("lima")));

    for (narrow_height, wide_height) in [(20, 20), (20, 14), (14, 26)] {
        pty.resize(24, narrow_height);
        pty.until(|vt| vt.rows().iter().any(|row| row.ends_with("lima")));
        pty.resize(100, wide_height);
        pty.until(|vt| live_frame(vt) && vt.typed() == draft && vt.status().contains(''));

        let rows = pty.vt.rows();
        for word in draft.split_whitespace() {
            assert_eq!(
                rows.iter().filter(|row| row.contains(word)).count(),
                1,
                "stale wrapped prompt row containing {word}:\n{}",
                numbered(&rows)
            );
        }
        assert!(
            !rows[pty.vt.prompt().unwrap() - 1].is_empty(),
            "blank band above the frame:\n{}",
            numbered(&rows)
        );
        assert_eq!(
            pty.vt
                .transcript()
                .iter()
                .filter(|row| *row == marker)
                .count(),
            1
        );
    }
}

/// Rebase uses the caret as its anchor, so it must also work when that caret is
/// in the middle of a prompt rather than at the bottom-right end.
#[test]
fn resizing_with_the_caret_inside_a_wrapped_prompt_keeps_its_logical_position() {
    let draft = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima";
    let left = 23;
    let cursor = draft.len() - left;
    let mut expected = draft.to_string();
    expected.insert(cursor, 'X');
    let mut pty = Session::new(&says("unused")).size(100, 14).start();
    pty.type_text(draft);
    pty.send(key::LEFT);
    for _ in 1..left {
        pty.send(key::LEFT);
    }
    pty.settle();
    let prompt = pty.vt.prompt().unwrap();
    assert_eq!(caret(&pty), (2 + cursor, prompt));

    pty.resize(22, 20);
    pty.until(|vt| {
        let prompt = vt.prompt().unwrap_or(usize::MAX);
        vt.size() == (22, 20) && vt.cy >= prompt && vt.cy < 18
    });
    pty.type_text("X");

    pty.resize(100, 20);
    pty.until(|vt| {
        vt.size() == (100, 20)
            && live_frame(vt)
            && vt.typed() == expected
            && vt.status().contains('')
    });
    let rows = pty.vt.rows();
    assert!(live_frame(&pty.vt), "{}", numbered(&rows));
    for word in draft.split_whitespace() {
        assert_eq!(
            rows.iter().filter(|row| row.contains(word)).count(),
            1,
            "stale wrapped prompt row containing {word}:\n{}",
            numbered(&rows)
        );
    }
    assert_eq!(caret(&pty), (2 + cursor + 1, pty.vt.prompt().unwrap()));

    pty.resize(100, 14);
    pty.until(|vt| vt.size() == (100, 14) && live_frame(vt));
}

/// A window can briefly become shorter than the frontend's four-row minimum
/// while it is dragged. The clipped frame must recover when there is room
/// again, with its input and append-only transcript intact.
#[test]
fn a_tiny_intermediate_resize_recovers_the_complete_frame() {
    let answer = "alpha\\n\\nbravo\\n\\ncharlie";
    let script = format!(
        r#"{{"window":200000,"steps":[{{"text":"{answer}","usage":{{"input":100,"output":10}}}}]}}"#
    );
    let mut pty = Session::new(&script).size(50, 14).start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.transcript().iter().any(|row| row == "charlie"));
    pty.type_text("draft");
    pty.until(|vt| vt.typed() == "draft");

    pty.resize(12, 2);
    pty.until_volatile_within(Duration::from_millis(900), |vt| vt.size() == (12, 2));
    pty.type_text("!");

    pty.resize(50, 14);
    pty.until(|vt| vt.size() == (50, 14) && vt.typed() == "draft!" && vt.status().contains(''));

    let rows = pty.vt.rows();
    assert_eq!(pty.vt.prompt(), Some(11), "{}", numbered(&rows));
    assert_eq!(
        rows.iter().filter(|row| row.contains('')).count(),
        1,
        "{}",
        numbered(&rows)
    );
    let transcript = pty.vt.transcript();
    for line in ["alpha", "bravo", "charlie"] {
        assert_eq!(
            transcript.iter().filter(|row| row.as_str() == line).count(),
            1,
            "{line:?} was lost or duplicated:\n{transcript:#?}"
        );
    }
}

/// Wide glyphs consume two physical columns even though they are one input
/// character. Resizing through widths that wrap them must keep the logical
/// cursor and the terminal's caret on the same side of the glyph.
#[test]
fn wide_glyphs_and_their_caret_survive_tiny_resize_cycles() {
    let draft = "界界界 abc 🙂 xyz";
    let mut pty = Session::new(&says("unused")).size(30, 10).start();
    pty.type_text(draft);
    pty.until(|vt| vt.typed() == draft);
    assert_eq!(caret(&pty), (19, 7));

    pty.resize(10, 4);
    pty.until(|vt| vt.size() == (10, 4) && vt.rows().iter().any(|row| row.contains("WAITING")));
    pty.resize(1, 1);
    pty.pump_for(Duration::from_millis(100));
    pty.type_text("X");
    pty.pump_for(Duration::from_millis(100));

    let expected = format!("{draft}X");
    pty.resize(30, 10);
    pty.until(|vt| vt.size() == (30, 10) && vt.typed() == expected && vt.status().contains(''));
    assert_eq!(caret(&pty), (20, 7));
}

/// A tiny height can clip the terminal cursor out of a tall wrapped prompt.
/// Its clamped physical row must not become permission to clear transcript
/// rows when the full live frame becomes visible again.
#[test]
fn clipping_a_tall_prompt_to_one_row_then_regrowing_preserves_everything() {
    let answer = "transcript-before-tall-prompt";
    let draft = "alpha bravo charlie delta echo foxtrot golf hotel";
    let mut pty = Session::new(&says(answer)).size(60, 20).start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.transcript().iter().any(|row| row == answer));
    pty.type_text(draft);
    pty.until(|vt| vt.typed() == draft);

    pty.resize(12, 1);
    pty.settle();
    pty.type_text("X");
    pty.settle();

    let expected = format!("{draft}X");
    pty.resize(60, 20);
    pty.until(|vt| vt.size() == (60, 20) && vt.typed() == expected && vt.status().contains(''));
    let transcript = pty.vt.transcript();
    assert_eq!(
        transcript
            .iter()
            .filter(|row| row.as_str() == answer)
            .count(),
        1,
        "{}",
        numbered(&pty.vt.rows())
    );
    assert_eq!(pty.vt.prompt(), Some(17));
}

/// Even dimensions too small to show the four-row frame are valid transient
/// states during a drag. Input still belongs to the hidden prompt, and every
/// subsequent resize must remain recoverable.
#[test]
fn pathological_tiny_resize_sequence_keeps_running_and_accepting_input() {
    let mut pty = Session::new(&says("answer survives")).size(60, 14).start();
    pty.type_text("draft");
    pty.until(|vt| vt.typed() == "draft");

    for (i, (width, height)) in [(1, 1), (2, 2), (4, 3), (8, 4), (20, 5)]
        .into_iter()
        .enumerate()
    {
        pty.resize(width, height);
        pty.settle();
        pty.type_text(&i.to_string());
        pty.settle();
    }

    pty.resize(60, 14);
    // Recovery rebuilds after a quiet period that a loaded machine can stretch
    // past the harness's settle window; wait for the rebuilt layout itself.
    pty.until(|vt| {
        vt.size() == (60, 14)
            && vt.typed() == "draft01234"
            && vt.status().contains('')
            && vt.prompt() == Some(11)
    });
    let rows = pty.vt.rows();
    assert_eq!(pty.vt.prompt(), Some(11), "{}", numbered(&rows));
    assert_eq!(
        rows.iter().filter(|row| row.contains('')).count(),
        1,
        "{}",
        numbered(&rows)
    );
}

/// Model events are deliberately drained ahead of terminal input. A long
/// stream can therefore keep a resize event waiting while completed Markdown
/// blocks are already being committed to native scrollback. Drawing against
/// the new ioctl size before handling that event must not eat those blocks.
#[test]
fn resizing_while_a_large_markdown_stream_starves_terminal_input_loses_nothing() {
    let answer = (0..3000)
        .map(|i| format!("stream-checkpoint-{i:04}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let script = format!(
        r#"{{"window":200000,"steps":[{{"text":{},"chunk":1,"usage":{{"input":100,"output":10}}}}]}}"#,
        serde_json::to_string(&answer).unwrap()
    );
    let mut pty = Session::new(&script).size(50, 14).start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile_within(Duration::from_secs(20), |vt| {
        vt.transcript()
            .iter()
            .any(|row| row == "stream-checkpoint-0500")
    });

    pty.grow_below(24);
    pty.resize(72, 24);
    pty.until_within(Duration::from_secs(30), |vt| {
        vt.size() == (72, 24)
            && vt.prompt() == Some(21)
            && vt
                .transcript()
                .iter()
                .any(|row| row == "stream-checkpoint-2999")
    });

    let transcript = pty.vt.transcript();
    for checkpoint in [
        "stream-checkpoint-0000",
        "stream-checkpoint-0500",
        "stream-checkpoint-1500",
        "stream-checkpoint-2999",
    ] {
        assert_eq!(
            transcript
                .iter()
                .filter(|row| row.as_str() == checkpoint)
                .count(),
            1,
            "{checkpoint} was lost or duplicated during resize"
        );
    }
    let rows = pty.vt.rows();
    assert_eq!(
        rows.iter().filter(|row| row.contains('')).count(),
        1,
        "{}",
        numbered(&rows)
    );
}

/// A shrink is more dangerous than a grow: ratatui's automatic resize clears
/// the entire screen when width decreases. Model output must not reach that
/// path while SIGWINCH is still waiting behind the event stream.
/// `--no-session` on an embedded host (the harness's default) saves nothing,
/// as in process: no journal of its own, no settings beside one, and a
/// resumed journal is read, not continued.
#[test]
fn an_unsaved_session_on_an_embedded_host_writes_nothing() {
    let mut pty = Session::new(&says("answered"))
        .resume(vec![
            bruh_core::Item::user("old question"),
            bruh_core::Item::assistant("old answer"),
        ])
        .start();
    let journal = Session::resume_journal();
    let before = std::fs::read(&journal).unwrap();
    pty.type_text("new question");
    pty.send(key::ENTER);
    pty.until(|vt| vt.transcript().iter().any(|row| row == "answered") && vt.prompt().is_some());
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(60));
    assert_eq!(
        std::fs::read(&journal).unwrap(),
        before,
        "the resumed journal changed"
    );
    let saved: Vec<_> = std::fs::read_dir(journal.parent().unwrap())
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name != "resume.jsonl")
        .filter(|name| name.ends_with(".jsonl") || name.ends_with(".settings.json"))
        .collect();
    assert!(saved.is_empty(), "saved: {saved:?}");

    // A fresh one, too, after a turn.
    let mut pty = Session::new(&says("fresh answer")).start();
    pty.type_text("fresh question");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.transcript().iter().any(|row| row == "fresh answer") && vt.prompt().is_some()
    });
    pty.send(key::CTRL_D);
    pty.wait_for_exit(Duration::from_secs(60));
    let saved: Vec<_> = std::fs::read_dir(journal.parent().unwrap())
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name != "resume.jsonl")
        .filter(|name| name.ends_with(".jsonl") || name.ends_with(".settings.json"))
        .collect();
    assert!(saved.is_empty(), "a fresh unsaved session saved: {saved:?}");
}

/// On a loaded machine the watcher falls behind the burst, and `Watch` used
/// to read on past the lag, skipping the dropped deltas (rows never written)
/// instead of sending a snapshot.
#[test]
fn narrowing_during_streaming_preserves_the_visible_transcript() {
    let answer = (0..1000)
        .map(|i| format!("checkpoint-{i:04}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let script = format!(
        r#"{{"window":200000,"steps":[{{"text":{},"chunk":1,"usage":{{"input":100,"output":10}}}}]}}"#,
        serde_json::to_string(&answer).unwrap()
    );
    for (cols, rows) in [(31, 20), (31, 12), (90, 28)] {
        let mut pty = Session::new(&script).size(70, 20).start();
        pty.type_text("go");
        pty.send(key::ENTER);
        pty.until_volatile(|vt| vt.transcript().iter().any(|row| row == "checkpoint-0200"));
        pty.stop();
        pty.pump_for(Duration::from_millis(30));
        let before = format!("{}\ncaret: {:?}", pty.vt.screen(), caret(&pty));
        let boundary = pty.raw.len();
        pty.resize(cols, rows);
        pty.resume();
        pty.until(|vt| {
            vt.transcript().iter().any(|row| row == "checkpoint-0999") && vt.status().contains('')
        });
        let transcript = pty.vt.transcript();
        for i in 0..1000 {
            let marker = format!("checkpoint-{i:04}");
            assert_eq!(
                transcript.iter().filter(|row| *row == &marker).count(),
                1,
                "lost or duplicated {marker} at {cols}x{rows}\n\
                 before resize:\n{before}\nfirst output after resize:\n{}",
                String::from_utf8_lossy(&pty.raw[boundary..pty.raw.len().min(boundary + 2000)])
                    .escape_debug()
            );
        }
    }
}

#[test]
fn a_resize_during_the_first_query_does_not_restore_the_shells_savepoint() {
    for term in ["xterm-256color", "foot", "xterm-kitty"] {
        let mut pty = Session::new(&says("unused"))
            .config("tui:\n  resize-scrollback: preserve\n")
            .term(term)
            .size(50, 20)
            .start_unready();
        pty.hold_replies(true);
        // The terminal may already have a shell-owned savepoint over real content.
        // Startup must not restore it when a resize invalidates its first placement
        // before bruh can establish its own saved origin.
        pty.vt.feed(b"shell history\x1b[1;1H\x1b7\x1b[3;1H");
        pty.until_asked();
        while pty.vt.cursor_reports == 0 {
            // Keyboard capability queries precede initial cursor placement.
            let reply = std::mem::take(&mut pty.vt.replies);
            pty.send(&reply);
            pty.until_asked();
        }
        pty.resize(40, 20);
        pty.hold_replies(false);
        pty.until(|vt| vt.prompt() == Some(17) && vt.status().contains("WAITING"));
        let transcript = pty.vt.transcript().join("\n");
        assert_eq!(
            transcript.matches("shell history").count(),
            1,
            "{term}: {transcript}"
        );
    }
}

#[test]
fn a_resize_while_the_cursor_query_is_waiting_uses_the_final_geometry() {
    let mut pty = Session::new(&says("unused"))
        .config("tui:\n  resize-scrollback: preserve\n")
        .resume(
            (0..40)
                .map(|i| bruh_core::Item::assistant(format!("anchor-{i:02}")))
                .collect(),
        )
        .size(50, 20)
        .start();
    pty.type_text("draft");
    pty.until(|vt| vt.typed() == "draft");
    pty.hold_replies(true);
    pty.resize(60, 30);
    pty.until_asked();
    pty.resize(40, 14);
    pty.type_text("!");
    pty.hold_replies(false);
    pty.until(|vt| vt.prompt() == Some(11) && vt.typed() == "draft!" && vt.status().contains(''));
    let transcript = pty.vt.transcript();
    for i in 0..40 {
        let marker = format!("anchor-{i:02}");
        assert_eq!(
            transcript.iter().filter(|row| *row == &marker).count(),
            1,
            "lost or duplicated {marker}"
        );
    }
    assert_eq!(
        pty.vt
            .rows()
            .iter()
            .filter(|row| row.contains("WAITING"))
            .count(),
        1
    );
}

#[test]
fn a_width_change_during_a_query_does_not_hold_the_intermediate_layout() {
    let mut pty = Session::new(&says("unused"))
        .config("tui:\n  resize-scrollback: preserve\n")
        .resume(vec![bruh_core::Item::assistant("transcript-anchor")])
        .size(100, 20)
        .start();
    let draft = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima";
    pty.type_text(draft);
    pty.until(|vt| vt.typed() == draft);
    pty.hold_replies(true);
    pty.resize(24, 20);
    pty.until_asked();
    pty.resize(100, 20);
    pty.hold_replies(false);
    pty.until(|vt| vt.typed() == draft && vt.rows()[18].contains(''));
    let rows = pty.vt.rows();
    assert_eq!(
        rows[pty.vt.prompt().unwrap() - 1],
        "transcript-anchor",
        "{}",
        numbered(&rows)
    );
    assert_eq!(rows.iter().filter(|row| row.starts_with('>')).count(), 1);
}

/// Nothing is happening, so nothing should run. The key reader used to poll
/// crossterm every 10 ms, and each timed poll spun for up to a millisecond:
/// a tenth of a core per idle session, forever. The frontend also ticked every
/// frame and the config watcher every 200 ms. An idle session sleeps: no
/// thread wakes, and no thread spins.
// Measured through /proc, which macOS does not have.
#[cfg(target_os = "linux")]
#[test]
fn an_idle_session_sleeps() {
    let mut pty = Session::new(&says("unused")).size(70, 20).start();
    pty.type_text("draft");
    pty.until(|vt| vt.typed() == "draft" && vt.status().contains("WAITING"));
    // Startup is not idleness: an embedded host (RFC 0037) finishes setting
    // its conversation up behind the first frame, waking once.
    pty.pump_for(Duration::from_secs(2));
    let (cpu, woken) = (pty.cpu_time(), pty.wakeups());
    pty.pump_for(Duration::from_secs(2));
    let spent = pty.cpu_time() - cpu;
    let woke: Vec<String> = pty
        .wakeups()
        .into_iter()
        .filter_map(|(tid, (name, now))| {
            let then = woken.get(&tid).map_or(0, |(_, then)| *then);
            (now > then).then(|| format!("{name} {tid}: {}", now - then))
        })
        .collect();
    assert!(
        spent < Duration::from_millis(50),
        "an idle session used {spent:?} of CPU in two seconds"
    );
    assert!(woke.is_empty(), "threads woke while idle: {woke:?}");
    pty.type_text("!");
    pty.until(|vt| vt.typed() == "draft!");
}

#[test]
fn a_same_size_bounce_repaints_cells_destroyed_at_the_intermediate_width() {
    let mut pty = Session::new(&says("unused")).size(70, 20).start();
    let draft = "draft with its tail beyond the tiny width";
    pty.type_text(draft);
    pty.until(|vt| vt.typed() == draft);
    let clears = pty.vt.history_clears;
    pty.stop();
    pty.resize(9, 20);
    pty.resize(70, 20);
    pty.resume();
    pty.until(|vt| vt.history_clears > clears && vt.typed() == draft && vt.status().contains(''));
}

#[test]
fn an_unanswered_resize_query_does_not_kill_the_session() {
    let mut pty = Session::new(&says("answer"))
        .config("tui:\n  resize-scrollback: preserve\n")
        .size(50, 20)
        .start();
    pty.type_text("draft");
    pty.until(|vt| vt.typed() == "draft");
    pty.hold_replies(true);
    pty.resize(60, 20);
    pty.until_asked();
    // Crossterm's query timeout is two seconds. Never answer this one.
    pty.vt.replies.clear();
    pty.until(|vt| vt.diagnostics_badge().as_deref() == Some("⚠ 1"));
    pty.hold_replies(false);
    pty.type_text("!");
    pty.until(|vt| vt.typed() == "draft!" && vt.status().contains(''));
    assert!(
        !pty.vt
            .transcript()
            .join("\n")
            .contains("cursor query timed out")
    );
    pty.send(key::CTRL_W);
    pty.until(|vt| {
        vt.screen().contains("Diagnostics") && vt.screen().contains("cursor query timed out")
    });
}

/// Losing the query reply must not throw away a valid relative origin and
/// strand the displaced frame by painting at a guessed bottom row instead.
#[test]
fn unanswered_resize_queries_keep_the_relative_live_origin() {
    for term in ["xterm-256color", "foot", "xterm-kitty"] {
        let mut pty = Session::new(&says("unused"))
            .config("tui:\n  resize-scrollback: preserve\n")
            .term(term)
            .size(80, 24)
            .start();
        pty.type_text("displaced-draft");
        pty.until(|vt| vt.typed() == "displaced-draft");
        pty.hold_replies(true);
        pty.resize(90, 24);
        if term != "xterm-kitty" {
            pty.vt.displace_tail_up(4, 3);
        } else {
            pty.vt.displace_redrawable_tail_up(4, 3);
        }
        pty.until_asked();
        let reply = std::mem::take(&mut pty.vt.replies);
        let reports = pty.vt.cursor_reports;
        pty.until(|vt| vt.diagnostics_badge().as_deref() == Some("⚠ 1"));
        let check = |pty: &harness::Pty, draft: &str| {
            let transcript = pty.vt.transcript().join("\n");
            assert_eq!(
                transcript.matches("WAITING").count(),
                1,
                "{term}: {transcript}"
            );
            assert_eq!(
                transcript.matches("displaced-draft").count(),
                1,
                "{term}: {transcript}"
            );
            assert_eq!(pty.vt.typed(), draft);
        };
        check(&pty, "displaced-draft");
        pty.hold_replies(false);
        pty.resize(100, 30);
        pty.send(&reply);
        pty.type_text("!");
        pty.until(|vt| vt.typed() == "displaced-draft!");
        check(&pty, "displaced-draft!");
        assert_eq!(pty.vt.cursor_reports, reports);
        assert!(
            !pty.vt
                .transcript()
                .join("\n")
                .contains("cursor query timed out")
        );
        pty.send(key::CTRL_W);
        pty.until(|vt| {
            vt.screen().contains("Diagnostics") && vt.screen().contains("cursor query timed out")
        });
    }
}

/// Coalesced signals, queued paste, multiple terminal sizes and a multi-line
/// caret, repeated without ever submitting a draft. No draft may become durable
/// transcript merely because the window manager sent another resize burst.
#[test]
fn seeded_resize_bursts_never_commit_a_live_prompt_to_scrollback() {
    let mut pty = Session::new(&says("unused"))
        .resume(
            (0..40)
                .map(|i| bruh_core::Item::assistant(format!("anchor-{i:02}")))
                .collect(),
        )
        .size(100, 24)
        .start();
    let mut seed = 0x51a7_u32;
    for i in 0..80 {
        let draft = format!("draft-{i:03} 界🙂\nmiddle-{i:03}\ntail-{i:03}");
        pty.stop();
        pty.send(key::CTRL_U);
        pty.send(&key::paste(&draft));
        for _ in 0..5 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let cols = 20 + (seed % 80) as u16;
            let rows = 8 + ((seed >> 16) % 30) as u16;
            pty.resize(cols, rows);
        }
        pty.resize(100, 24);
        pty.resume();
        pty.until_volatile(|vt| {
            vt.sync_depth == 0
                && vt.rows()[21] == format!("  tail-{i:03}")
                && vt.rows()[22].contains('')
        });
        assert_eq!(caret(&pty), (10, 21), "burst {i} moved the caret");
        let transcript = pty.vt.transcript();
        for prefix in ["> draft-", "  middle-", "  tail-"] {
            assert_eq!(
                transcript
                    .iter()
                    .filter(|row| row.starts_with(prefix))
                    .count(),
                1,
                "burst {i}, stale {prefix}:\n{}",
                numbered(&pty.vt.rows())
            );
        }
        for n in 0..40 {
            let marker = format!("anchor-{n:02}");
            assert_eq!(
                transcript.iter().filter(|row| *row == &marker).count(),
                1,
                "burst {i}, lost {marker}"
            );
        }
    }
}

/// Cursor reports have no request id. Once one times out, a late answer must
/// never be accepted as the answer for a later frame at a different position.
#[test]
fn a_late_cursor_reply_cannot_poison_a_subsequent_resize() {
    let mut pty = Session::new(&says("unused"))
        .config("tui:\n  resize-scrollback: preserve\n")
        .resume(
            (0..40)
                .map(|i| bruh_core::Item::assistant(format!("anchor-{i:02}")))
                .collect(),
        )
        .size(50, 20)
        .start();
    pty.type_text("draft");
    pty.until(|vt| vt.typed() == "draft");
    pty.hold_replies(true);
    pty.resize(60, 20);
    pty.until_asked();
    let reply = std::mem::take(&mut pty.vt.replies);
    let reports = pty.vt.cursor_reports;
    pty.until(|vt| vt.diagnostics_badge().as_deref() == Some("⚠ 1"));
    pty.hold_replies(false);
    pty.resize(60, 14);
    pty.send(&reply);
    pty.type_text("!");
    pty.until(|vt| vt.prompt() == Some(11) && vt.typed() == "draft!" && vt.status().contains(''));
    assert_eq!(
        pty.vt.cursor_reports, reports,
        "queried again with an untagged answer outstanding"
    );
    let transcript = pty.vt.transcript();
    for n in 0..40 {
        let marker = format!("anchor-{n:02}");
        assert_eq!(
            transcript.iter().filter(|row| *row == &marker).count(),
            1,
            "lost {marker}"
        );
    }
    assert!(!transcript.join("\n").contains("cursor query timed out"));
    pty.send(key::CTRL_W);
    pty.until(|vt| {
        vt.screen().contains("Diagnostics") && vt.screen().contains("cursor query timed out")
    });
}

/// Keystrokes queued beside SIGWINCH survive the reader's acknowledged pause
/// and the cursor query, without being reordered or mistaken for query traffic.
#[test]
fn typing_during_each_resize_keeps_every_queued_key_in_order() {
    let mut pty = Session::new(&says("unused")).size(60, 14).start();
    let sizes = [(31, 9), (80, 22), (17, 6), (72, 18), (9, 3), (61, 14)];
    for (i, (width, height)) in sizes.into_iter().enumerate() {
        pty.resize(width, height);
        pty.type_text(&i.to_string());
    }

    pty.until(|vt| {
        vt.size() == (61, 14)
            && vt.history_clears >= 1
            && vt.typed() == "012345"
            && vt.status().contains('')
    });
    let rows = pty.vt.rows();
    assert_eq!(pty.vt.prompt(), Some(11), "{}", numbered(&rows));
    assert_eq!(
        rows.iter().filter(|row| row.contains('')).count(),
        1,
        "{}",
        numbered(&rows)
    );
}

/// Reflow can move the old live frame over the visible transcript tail. Those
/// rows are already durable; rebasing must restore them rather than preserving
/// the holes and fragments the terminal's physical move left behind.
#[test]
fn horizontal_reflow_cannot_erase_the_visible_transcript_tail() {
    let items = (0..100)
        .map(|i| bruh_core::Item::assistant(format!("reflow-checkpoint-{i:03}")))
        .collect();
    let mut pty = Session::new(&says("unused"))
        .resume(items)
        .size(50, 14)
        .start();

    // Foot can reflow the live tail upward across rows that held recent output.
    // Model that physical move, then let the real SIGWINCH path reconcile it.
    pty.resize_reflowing_tail(60, 14, 4, 3);
    pty.until(|vt| vt.rows()[12].contains(''));

    let transcript = pty.vt.transcript();
    for checkpoint in 0..100 {
        let marker = format!("reflow-checkpoint-{checkpoint:03}");
        assert_eq!(
            transcript
                .iter()
                .filter(|row| row.as_str() == marker)
                .count(),
            1,
            "{marker} was erased or duplicated by reflow:\n{}",
            numbered(&pty.vt.rows())
        );
    }
}

/// Reflow can move the old live frame away from the new bottom edge. It still
/// has to be found and erased before the replacement is painted.
#[test]
fn horizontal_reflow_does_not_strand_the_live_frame() {
    let mut pty = Session::new(&says("unused")).size(50, 14).start();
    pty.type_text("draft 界🙂 survives reflow");
    pty.until(|vt| vt.typed() == "draft 界🙂 survives reflow");

    // Foot and other reflowing terminals can move the live tail independently
    // of the new bottom edge when width changes. The resize handler must find
    // the frame at its reflowed cursor, not clear and redraw only the bottom.
    pty.resize_displacing_tail(60, 14, 4, 3);
    pty.until(live_frame);

    let rows = pty.vt.rows();
    assert_eq!(
        rows.iter().filter(|row| row.contains('')).count(),
        1,
        "reflow stranded an old status bar: {rows:#?}"
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.as_str() == "> draft 界🙂 survives reflow")
            .count(),
        1,
        "reflow stranded or erased the live prompt: {rows:#?}"
    );
}

/// Resize events also arrive while a provider or tool owns the turn loop. The
/// old live region must be erased and rebuilt immediately, not stranded in the
/// transcript until the turn finishes.
#[test]
fn resizing_mid_turn_leaves_one_prompt_and_one_status_bar() {
    let script = r#"{"window":200000,"steps":[
        {"calls":[{"id":"a","name":"sleep","args":"{\"ms\":2500}"}],
         "usage":{"input":100,"output":10}},
        {"text":"done","usage":{"input":200,"output":5}}]}"#;
    let mut pty = Session::new(script).size(50, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|r| r.contains("sleep ") && !r.starts_with('•'))
    });
    pty.type_text("draft while waiting");
    pty.until_volatile(|vt| vt.typed() == "draft while waiting");

    pty.resize(70, 20);
    pty.until_volatile(|vt| {
        vt.size() == (70, 20) && vt.typed() == "draft while waiting" && vt.rows()[18].contains('')
    });

    let rows = pty.vt.rows();
    assert_eq!(
        rows.iter().filter(|row| row.contains('')).count(),
        1,
        "stale status bar after mid-turn resize: {rows:#?}"
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.as_str() == "> draft while waiting")
            .count(),
        1,
        "stale prompt after mid-turn resize: {rows:#?}"
    );
}

/// Bytes already accepted by a PTY are not necessarily consumed by its
/// terminal. Replay old-size paints and a completed turn AFTER reflow, before
/// letting the frontend see SIGWINCH or issue any corrective repaint.
#[test]
fn queued_output_survives_reflow_before_the_terminal_consumes_it() {
    let answer = "queued-head 日本 é 👩‍💻 ".to_string() + &"padding ".repeat(12) + "queued-tail";
    let script = format!(
        r#"{{"steps":[
        {{"calls":[{{"id":"wait","name":"sleep","args":"{{\"ms\":200}}"}}]}},
        {{"text":{}}}]}}"#,
        harness::json_string(&answer)
    );
    for term in ["xterm-256color", "foot"] {
        let mut pty = Session::new(&script).term(term).size(80, 20).start();
        pty.type_text("go");
        pty.send(key::ENTER);
        pty.until_volatile(|vt| vt.status().contains("TOOLCLL"));
        pty.hold_output(true);
        pty.pump_for(Duration::from_millis(450));
        pty.stop();
        pty.pump_for(Duration::from_millis(20));
        pty.resize_displacing_tail(45, 14, 5, 2);
        pty.hold_output(false);
        // No recovery has run. The queued bytes themselves must remain safe.
        let transcript = pty.vt.transcript().join("\n");
        assert_eq!(transcript.matches("WAITING").count(), 1, "{transcript}");
        assert!(!transcript.contains("TOOLCLL"), "{transcript}");
        assert!(
            !transcript
                .chars()
                .any(|c| (0x2801..=0x28ff).contains(&(c as u32))),
            "{transcript}"
        );
        assert_eq!(transcript.matches("queued-head").count(), 1, "{transcript}");
        let compact: String = transcript.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(compact.matches("queued-tail").count(), 1, "{transcript}");
        pty.resume();
        pty.until(|vt| vt.status().contains("WAITING") && vt.prompt() == Some(11));
        assert_eq!(
            pty.vt
                .transcript()
                .iter()
                .filter(|row| row.contains(''))
                .count(),
            1
        );
    }
}

/// Recovery output can wait in the PTY too. A second reflow after the cursor
/// query but before consuming its replacement must not strand the first frame.
#[test]
fn queued_resize_recovery_follows_the_origin_after_another_reflow() {
    for term in ["xterm-256color", "foot", "xterm-kitty"] {
        let mut pty = Session::new(r#"{"steps":[]}"#)
            .config("tui:\n  resize-scrollback: preserve\n")
            .term(term)
            .size(80, 24)
            .start();
        pty.type_text("live-draft");
        pty.until(|vt| vt.typed() == "live-draft");
        pty.hold_replies(true);
        pty.resize(90, 24);
        pty.until_asked();
        pty.hold_output(true);
        pty.hold_replies(false);
        pty.pump_for(Duration::from_millis(300));
        pty.stop();
        pty.pump_for(Duration::from_millis(20));
        pty.vt.resize(100, 24);
        if term != "xterm-kitty" {
            pty.vt.displace_tail_up(4, 3);
        } else {
            pty.vt.displace_redrawable_tail_up(4, 3);
        }
        pty.hold_output(false);
        let check = |pty: &harness::Pty| {
            let transcript = pty.vt.transcript().join("\n");
            assert_eq!(
                transcript.matches("WAITING").count(),
                1,
                "{term}: {transcript}"
            );
            assert_eq!(
                transcript.matches("live-draft").count(),
                1,
                "{term}: {transcript}"
            );
        };
        check(&pty);
        pty.resize(100, 24);
        pty.resume();
        pty.until(|vt| vt.typed() == "live-draft" && vt.status().contains("WAITING"));
        check(&pty);
    }
}

/// A stale absolute recovery can also clear newly revealed history, not just
/// leave an old status bar. Check the whole transcript before the next repair.
#[test]
fn queued_resize_recovery_never_erases_history_after_a_height_change() {
    for term in ["xterm-256color", "foot", "xterm-kitty"] {
        for height in [14, 30] {
            let items = (0..80)
                .map(|i| bruh_core::Item::assistant(format!("checkpoint-{i:03}")))
                .collect();
            let mut pty = Session::new(&says("after recovery"))
                .config("tui:\n  resize-scrollback: preserve\n")
                .term(term)
                .size(80, 24)
                .resume(items)
                .start();
            pty.type_text("live-draft");
            pty.until(|vt| vt.typed() == "live-draft");
            pty.hold_replies(true);
            pty.resize(90, 24);
            pty.until_asked();
            pty.hold_output(true);
            pty.hold_replies(false);
            pty.pump_for(Duration::from_millis(300));
            pty.stop();
            pty.pump_for(Duration::from_millis(20));
            pty.vt.resize(100, height);
            pty.hold_output(false);
            let check = |pty: &harness::Pty| {
                let transcript = pty.vt.transcript().join("\n");
                assert_eq!(
                    transcript.matches("WAITING").count(),
                    1,
                    "{term}: {transcript}"
                );
                assert_eq!(
                    transcript.matches("live-draft").count(),
                    1,
                    "{term}: {transcript}"
                );
                for i in 0..80 {
                    let marker = format!("checkpoint-{i:03}");
                    assert_eq!(
                        transcript.matches(&marker).count(),
                        1,
                        "{term}: {marker}: {transcript}"
                    );
                }
            };
            check(&pty);
            pty.resize(100, height as u16);
            pty.resume();
            pty.until(|vt| vt.typed() == "live-draft" && vt.status().contains("WAITING"));
            check(&pty);
            pty.send(key::ENTER);
            pty.until(|vt| vt.transcript().iter().any(|row| row == "after recovery"));
            check(&pty);
        }
    }
}

/// A frame can already be in the PTY when Kitty copies its marked live tail
/// to a different row. The cursor follows that copy; DECSC does not. Ordinary
/// painting must not strand the copied first rows above an old absolute CUP.
#[test]
fn kitty_queued_growth_follows_the_copied_prompt_before_resize_recovery() {
    let mut pty = Session::new(r#"{"steps":[]}"#)
        .config("tui:\n  resize-scrollback: preserve\n")
        .term("xterm-kitty")
        .size(80, 24)
        .start();
    pty.type_text("live-first");
    pty.send(key::CTRL_J);
    pty.type_text("live-second");
    pty.send(key::CTRL_J);
    pty.type_text("live-third");
    pty.until(|vt| vt.rows().iter().any(|row| row == "  live-third"));

    pty.hold_output(true);
    pty.send(key::CTRL_J);
    pty.type_text("live-fourth");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !pty.written().contains("live-fourth") {
        assert!(
            std::time::Instant::now() < deadline,
            "draft was not painted"
        );
        pty.pump(Duration::from_millis(20));
    }
    pty.stop();
    pty.pump_for(Duration::from_millis(20));
    // The terminal has moved, but the application has not seen new geometry.
    pty.vt.resize(90, 24);
    pty.vt.displace_redrawable_tail_up(6, 2);
    pty.hold_output(false);
    let transcript = pty.vt.transcript().join("\n");
    for marker in [
        "live-first",
        "live-second",
        "live-third",
        "live-fourth",
        "WAITING",
    ] {
        assert_eq!(
            transcript.matches(marker).count(),
            1,
            "{marker}:\n{transcript}"
        );
    }

    pty.resize(90, 24);
    pty.resume();
    // Keep the copied origin; do not shift the frame down one row merely to
    // align its bottom, since that shift could arrive after another reflow.
    pty.until(|vt| vt.size() == (90, 24) && vt.cy == 20 && vt.cx == 13);
    let transcript = pty.vt.transcript().join("\n");
    assert_eq!(transcript.matches("live-first").count(), 1, "{transcript}");
    assert_eq!(transcript.matches("WAITING").count(), 1, "{transcript}");
}

/// History insertion leaves the physical cursor at the new origin, not at
/// the old editor offset. A queued replacement must not move up a second time
/// and erase the output it just accepted.
#[test]
fn kitty_queued_history_keeps_output_and_one_live_frame_after_prompt_copy() {
    let answer = "queued-head 日本 é 👩‍💻 ".to_string() + &"padding ".repeat(12) + "queued-tail";
    let script = format!(
        r#"{{"steps":[
        {{"calls":[{{"id":"wait","name":"sleep","args":"{{\"ms\":200}}"}}]}},
        {{"text":{}}}]}}"#,
        harness::json_string(&answer)
    );
    let mut pty = Session::new(&script)
        .term("xterm-kitty")
        .size(80, 20)
        .start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("TOOLCLL"));
    pty.hold_output(true);
    let start = pty.raw.len();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        let written = String::from_utf8_lossy(&pty.raw[start..]);
        if written
            .split_once("queued-tail")
            .is_some_and(|(_, tail)| tail.contains("WAITING"))
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "answer was not painted"
        );
        pty.pump(Duration::from_millis(20));
    }
    pty.stop();
    pty.pump_for(Duration::from_millis(20));
    pty.vt.resize(45, 14);
    pty.vt.displace_redrawable_tail_up(5, 2);
    pty.hold_output(false);
    let transcript = pty.vt.transcript().join("\n");
    assert_eq!(transcript.matches("queued-head").count(), 1, "{transcript}");
    let compact: String = transcript.chars().filter(|c| !c.is_whitespace()).collect();
    assert_eq!(compact.matches("queued-tail").count(), 1, "{transcript}");
    assert_eq!(transcript.matches("WAITING").count(), 1, "{transcript}");
    assert!(!transcript.contains("TOOLCLL"), "{transcript}");
    pty.resize(45, 14);
    pty.resume();
    pty.until(|vt| vt.status().contains("WAITING") && vt.prompt() == Some(11));
    assert_eq!(
        pty.vt
            .transcript()
            .join("\n")
            .matches("queued-head")
            .count(),
        1
    );
}

/// Keep resize recovery out of a continuous drag without parking the event
/// loop or losing input/output that arrives before geometry settles.
#[test]
fn continuous_resizes_defer_queries_but_keep_input_and_completed_output() {
    let script = r#"{"steps":[{"text":"Output completed during drag.","delay_ms":100}]}"#;
    let mut pty = Session::new(script)
        .config("tui:\n  resize-scrollback: preserve\n")
        .size(80, 20)
        .start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("PROVIDR"));
    let queries = pty.vt.cursor_reports;
    for (i, byte) in b"drag-draft".iter().enumerate() {
        pty.resize(81 - (i % 2) as u16, 20 + (i % 2) as u16);
        pty.send(&[*byte]);
        pty.pump_for(Duration::from_millis(30));
        assert_eq!(
            pty.vt.cursor_reports, queries,
            "queried during a resize burst"
        );
    }
    pty.until(|vt| {
        vt.typed() == "drag-draft"
            && vt.status().contains("WAITING")
            && vt
                .transcript()
                .iter()
                .any(|row| row == "Output completed during drag.")
    });
    let transcript = pty.vt.transcript();
    assert_eq!(
        transcript
            .iter()
            .filter(|row| row.as_str() == "Output completed during drag.")
            .count(),
        1
    );
    assert_eq!(transcript.iter().filter(|row| row.contains('')).count(), 1);
    assert_eq!(
        transcript
            .iter()
            .filter(|row| row.as_str() == "> drag-draft")
            .count(),
        1
    );
    assert!(pty.vt.cursor_reports > queries);
}

#[test]
fn rebuild_reflows_native_history_and_keeps_subsequent_turns_working() {
    let prose = "- **Reflow marker** followed by enough words to fill a wide line with 界🙂.\n\n| Name | Value |\n| --- | --- |\n| full-cell-content-restored | 123 |";
    for term in ["xterm-256color", "foot", "xterm-kitty"] {
        let mut pty = Session::new(&says("A later answer after rebuilding."))
            .term(term)
            .size(18, 16)
            .resume(vec![bruh_core::Item::assistant(prose)])
            .start();
        assert!(
            !pty.vt
                .transcript()
                .join("\n")
                .contains("full-cell-content-restored")
        );
        pty.vt.scrollback.insert(0, "pre-bruh shell output".into());
        pty.type_text("draft to keep");
        pty.send(key::LEFT);
        pty.send(key::LEFT);
        pty.settle();
        let reports = pty.vt.cursor_reports;
        for (width, height) in [(100, 24), (9, 8), (50, 18), (100, 24)] {
            let clears = pty.vt.history_clears;
            pty.resize(width, height);
            pty.until(|vt| {
                vt.history_clears > clears && vt.rows().iter().any(|row| row.contains("WAITING"))
            });
            assert_eq!(
                pty.vt.cursor_reports, reports,
                "rebuild unexpectedly queried placement"
            );
            if width == 100 {
                let text = pty.vt.transcript().join("\n");
                assert_eq!(
                    text.matches(
                        "Reflow marker followed by enough words to fill a wide line with 界🙂."
                    )
                    .count(),
                    1,
                    "{text}"
                );
                assert_eq!(
                    text.matches("full-cell-content-restored").count(),
                    1,
                    "{text}"
                );
                assert!(!text.contains("pre-bruh shell output"));
                assert_eq!(pty.vt.typed(), "draft to keep");
                assert_eq!(caret(&pty), (13, height as usize - 3));
            }
        }
        pty.type_text("X");
        pty.until(|vt| vt.typed() == "draft to keXep");
        pty.send(key::ENTER);
        pty.until(|vt| {
            vt.transcript()
                .iter()
                .any(|row| row == "A later answer after rebuilding.")
        });
        let clears = pty.vt.history_clears;
        pty.send(key::CTRL_L);
        pty.until(|vt| {
            vt.history_clears > clears
                && vt
                    .transcript()
                    .iter()
                    .filter(|row| row.as_str() == "A later answer after rebuilding.")
                    .count()
                    == 1
        });
        assert_eq!(
            pty.vt
                .transcript()
                .join("\n")
                .matches("draft to keXep")
                .count(),
            1
        );
    }
}

#[test]
fn explicit_rebuild_is_atomic_preserves_the_draft_and_does_not_touch_the_journal() {
    let prose = "A sentence that was originally wrapped inside a very narrow terminal.";
    let mut pty = Session::new(&says("unused"))
        .session()
        .size(20, 16)
        .config("tui:\n  resize-scrollback: preserve\n")
        .resume(vec![bruh_core::Item::assistant(prose)])
        .start();
    let journal = Session::resume_journal();
    let before = std::fs::read(&journal).unwrap();
    pty.vt.scrollback.insert(0, "pre-bruh shell output".into());
    let reports = pty.vt.cursor_reports;
    pty.resize(100, 24);
    pty.until(|vt| vt.cursor_reports > reports && vt.status().contains(''));
    assert_eq!(pty.vt.history_clears, 0);
    assert!(
        pty.vt
            .transcript()
            .iter()
            .any(|row| row == "pre-bruh shell output")
    );
    pty.type_text("preserved draft 界🙂");
    pty.until(|vt| vt.typed() == "preserved draft 界🙂");
    pty.vt.capture_frames = true;
    pty.vt.frames.clear();
    pty.send(key::CTRL_L);
    pty.until(|vt| vt.history_clears == 1 && vt.transcript().iter().any(|row| row == prose));
    for frame in &pty.vt.frames {
        assert_eq!(
            frame.iter().filter(|row| row.contains("WAITING")).count(),
            1,
            "{}",
            numbered(frame)
        );
        assert!(
            frame.iter().any(|row| row == "> preserved draft 界🙂"),
            "{}",
            numbered(frame)
        );
    }
    assert!(!pty.vt.frames.is_empty());
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert!(
        !pty.vt
            .transcript()
            .iter()
            .any(|row| row == "pre-bruh shell output")
    );
    pty.vt.capture_frames = false;
    pty.send(key::CTRL_U);
    pty.type_text(":redraw");
    pty.send(key::ENTER);
    pty.until(|vt| vt.history_clears == 2 && vt.typed().is_empty());
    assert_eq!(std::fs::read(&journal).unwrap(), before);
}

#[test]
fn rebuild_waits_for_resize_quiet_while_input_and_the_model_continue() {
    let mut pty =
        Session::new(r#"{"steps":[{"text":"Answer completed during drag.","delay_ms":100}]}"#)
            .size(80, 20)
            .start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("PROVIDR"));
    let queries = pty.vt.cursor_reports;
    for (i, byte) in b"drag-draft".iter().enumerate() {
        pty.resize(80 + (i % 2) as u16, 20 + (i % 2) as u16);
        pty.send(&[*byte]);
        pty.pump_for(Duration::from_millis(30));
        assert_eq!(pty.vt.history_clears, 0, "replayed in the middle of a drag");
        assert_eq!(pty.vt.cursor_reports, queries);
    }
    pty.until(|vt| {
        vt.history_clears == 1 && vt.typed() == "drag-draft" && vt.status().contains("WAITING")
    });
    let transcript = pty.vt.transcript().join("\n");
    assert_eq!(
        transcript.matches("Answer completed during drag.").count(),
        1
    );
    assert_eq!(transcript.matches("> drag-draft").count(), 1);
    assert_eq!(transcript.matches("WAITING").count(), 1);
    assert_eq!(pty.vt.cursor_reports, queries);
}

// ---- markdown, on a real terminal -------------------------------------
//
// The unit tests assert on rows and styles a mock `Screen` was handed. These
// assert on what a terminal actually has in its grid afterwards: the escape
// sequences were emitted, parsed, and landed on the cells claimed. A renderer
// can be right about rows and still write them to the wrong place.

/// SGR foreground indices, as this terminal reports them.
const GREEN: Option<u8> = Some(2);
const MAGENTA: Option<u8> = Some(5);

#[test]
fn markdown_lands_on_the_terminal_with_its_styles() {
    let answer = "# Heading\\n\\nSome **bold** words.\\n\\n- item one\\n- item two\\n\\n```rust\\nlet x = 1;\\n```\\n\\ndone";
    let script = format!(
        r#"{{"window":200000,"steps":[{{"text":"{answer}","chunk":5,"usage":{{"input":100,"output":10}}}}]}}"#
    );
    let mut pty = Session::new(&script).size(44, 20).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "done"));

    let rows = pty.vt.rows();
    let row = |needle: &str| {
        rows.iter()
            .position(|r| r.trim_start() == needle)
            .unwrap_or_else(|| panic!("{needle:?} is not on screen:\n{rows:#?}"))
    };

    // A heading is bold and coloured, and its hashes are gone.
    let heading = row("Heading");
    assert_eq!(
        pty.vt.style_of(heading),
        (MAGENTA, false, true, false),
        "a heading lost its style:\n{rows:#?}"
    );

    // Bold prose is bold at the word, not at the row.
    let prose = row("Some bold words.");
    let at = rows[prose].find("bold").expect("the word");
    assert!(pty.vt.bold_at(at, prose), "{:#?}", rows[prose]);
    assert!(!pty.vt.bold_at(at - 1, prose), "the space before it is not");

    // Code is indented, the fence is not content, and a fence that names its
    // language is syntax-coloured: the keyword, not the whole row.
    let code = row("let x = 1;");
    assert_eq!(rows[code], "  let x = 1;");
    let keyword = pty.vt.fg_at(2, code);
    assert!(keyword.is_some() && keyword != GREEN, "{:#?}", rows[code]);
    assert_ne!(pty.vt.fg_at(6, code), keyword, "{:#?}", rows[code]);

    // List markers are drawn, not typed.
    assert_eq!(rows[row("• item one")], "• item one");

    for junk in ["**", "```", "# ", "- item"] {
        assert!(
            !rows.iter().any(|r| r.contains(junk)),
            "{junk:?} leaked onto the screen:\n{rows:#?}"
        );
    }
}

#[test]
fn a_code_fence_appears_on_the_terminal_line_by_line() {
    // Six-character deltas, so every line arrives in pieces. Each complete
    // line has to be on screen before the fence closes — a four-hundred-line
    // block cannot wait for its ending.
    let answer = "```rust\\nlet a = 1;\\nlet b = 2;\\nlet c = 3;\\n```\\n\\nend";
    let script = format!(
        r#"{{"window":200000,"steps":[{{"text":"{answer}","chunk":6,"delay_ms":1,"usage":{{"input":100,"output":10}}}}]}}"#
    );
    let mut pty = Session::new(&script).size(40, 12).start();

    pty.type_text("go");
    pty.send(key::ENTER);

    // Each line, in order, while the turn is still running.
    for line in ["let a = 1;", "let b = 2;", "let c = 3;"] {
        pty.until(|vt| vt.transcript().iter().any(|r| r.trim() == line));
    }
    pty.until(|vt| vt.rows().iter().any(|r| r == "end"));

    // And exactly once each, with the closing fence adding nothing.
    let seen = pty.vt.transcript();
    for line in ["let a = 1;", "let b = 2;", "let c = 3;"] {
        assert_eq!(
            seen.iter().filter(|r| r.trim() == line).count(),
            1,
            "{line:?} was drawn twice:\n{seen:#?}"
        );
    }
}

#[test]
fn example_list_blocks_reach_the_terminal_once_and_in_order() {
    // The pure renderer and TUI tests check every intermediate delta. This
    // checks the physical insertion/shrink path: a prefix leaving a list must
    // not leave a duplicate behind in the terminal's live viewport.
    let answer = format!(
        "{}\nEXAMPLE-END",
        include_str!("../../md/tests/fixtures/nested-release-notes.md")
    );
    for (width, height, chunk) in [(36, 12, 1), (80, 24, 13)] {
        let script = serde_json::json!({
            "window": 200000,
            "steps": [{"text": answer, "chunk": chunk, "usage": {"input": 100, "output": 10}}]
        })
        .to_string();
        let mut pty = Session::new(&script).size(width, height).start();
        pty.type_text("go");
        pty.send(key::ENTER);
        pty.until(|vt| {
            vt.rows().iter().any(|row| row.contains("WAITING"))
                && vt.transcript().iter().any(|row| row == "EXAMPLE-END")
        });

        let expected: Vec<_> = bruh_md::render(&answer, width as usize)
            .into_iter()
            .map(|row| row.text())
            .collect();
        let transcript = pty.vt.transcript();
        assert_eq!(
            transcript
                .windows(expected.len())
                .filter(|rows| *rows == expected)
                .count(),
            1,
            "list rows were lost, duplicated or reordered at {width}x{height}:\n{}",
            numbered(&transcript)
        );
        for needle in [
            "item.field",
            "Matcher.Accepts",
            "ExamplePredicate",
            "EXAMPLE-END",
        ] {
            assert_eq!(
                transcript.iter().filter(|row| row.contains(needle)).count(),
                1,
                "{needle:?} appeared more than once at {width}x{height}:\n{}",
                numbered(&transcript)
            );
        }
        assert!(misplaced(&pty.vt).is_none(), "{}", pty.vt.screen());
        assert_eq!(
            pty.vt.prompt(),
            Some(height as usize - 3),
            "{}",
            pty.vt.screen()
        );
    }
}

#[test]
fn a_paragraph_is_written_once_and_stays_put() {
    // The live region holds the open paragraph and the transcript takes it when
    // it closes. The bug that would show here is the text appearing twice, or
    // the region leaving a copy of itself behind when it shrinks.
    let answer = "First a paragraph long enough to need three rows of this narrow terminal to hold all of it.\\n\\nThen a second one.\\n\\ndone";
    let script = format!(
        r#"{{"window":200000,"steps":[{{"text":"{answer}","chunk":4,"delay_ms":1,"usage":{{"input":100,"output":10}}}}]}}"#
    );
    let mut pty = Session::new(&script).size(36, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "done"));

    let seen = pty.vt.transcript();
    let joined = seen.join(" ");
    assert_eq!(seen.iter().filter(|row| row.as_str() == "done").count(), 1);
    for phrase in ["First a paragraph", "Then a second one."] {
        assert_eq!(
            joined.matches(phrase).count(),
            1,
            "{phrase:?} appears twice:\n{seen:#?}"
        );
    }
    // Reflowed to the terminal, not to the model's line breaks.
    assert!(
        seen.iter().any(|r| r.len() > 25 && r.len() <= 36),
        "the paragraph did not wrap to the width:\n{seen:#?}"
    );
}

#[test]
fn the_prompt_still_sits_below_a_growing_block() {
    // The region grows while a paragraph is written. The prompt, the status bar
    // and the caret have to move with it, and there must be exactly one of each.
    let answer: String = (1..=30).map(|i| format!("word{i} ")).collect();
    let script = format!(
        r#"{{"window":200000,"steps":[{{"text":"{answer}","chunk":8,"delay_ms":2,"usage":{{"input":100,"output":10}}}}]}}"#
    );
    let mut pty = Session::new(&script).size(40, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.transcript().iter().any(|r| r.contains("word30")));

    let rows = pty.vt.rows();
    let prompt = pty.vt.prompt().expect("a prompt");
    assert_eq!(
        rows.iter().filter(|r| r.contains('')).count(),
        1,
        "more than one status bar:\n{rows:#?}"
    );
    assert_eq!(
        prompt + 2,
        rows.len() - 1,
        "the region left the bottom:\n{rows:#?}"
    );
    assert_eq!(caret(&pty), (2, prompt), "the caret left the prompt");
}

// ---- the region has to stay where it was put -------------------------------
//
// The report: "as we go from TOOLCLL to PROVIDR the black space under the
// command line gets bigger, and smaller again when it goes back". The live
// region's top stays where it is, so rows it gives back become a blank band
// between the command line and the bottom of the screen, and nothing but an
// insertion above the region can close it again. A turn is full of shrinks — a
// spinner stops when its tool answers, a paragraph closes when the next one
// starts — and each one walked the status bar and the command line up the
// screen until the next line of output pushed them back down.

/// A turn with everything in it: prose long enough to need several rows of the
/// live region, three tools that finish at different times, and a second round
/// trip after them, so the phase goes PROVIDR → TOOLCLL → PROVIDR twice.
fn a_busy_turn() -> String {
    let long = "Here is what I am going to do about all of this, at some \
                length, so that the open block needs several rows of the live \
                region while it is being written.";
    format!(
        r#"{{"window":200000,"steps":[
        {{"text":"{long}","chunk":4,"calls":[
            {{"id":"a","name":"sleep","args":"{{\"ms\":700}}"}},
            {{"id":"b","name":"sleep","args":"{{\"ms\":1100}}"}},
            {{"id":"c","name":"sleep","args":"{{\"ms\":1500}}"}}],
          "usage":{{"input":200,"output":20}}}},
        {{"text":"One more look, then.","chunk":4,"delay_ms":400,
          "calls":[{{"id":"d","name":"sleep","args":"{{\"ms\":900}}"}}],
          "usage":{{"input":300,"output":30}}}},
        {{"text":"All done.","delay_ms":400,"usage":{{"input":400,"output":40}}}}]}}"#
    )
}

/// Where the region sits, as a fault or nothing.
///
/// The invariant is one thing: the status bar is the second-to-last row of the
/// screen and the command/message line is the last. That is what "against the
/// bottom" means, and every way the region can walk breaks it.
fn misplaced(vt: &harness::vt::Vt) -> Option<String> {
    let rows = vt.rows();
    let bars: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.contains('').then_some(i))
        .collect();
    // Mid-repaint there can be no bar at all; that frame says nothing.
    if bars.is_empty() {
        return None;
    }
    if bars.len() > 1 {
        return Some(format!(
            "{} status bars, at {bars:?}:\n{}",
            bars.len(),
            numbered(&rows)
        ));
    }
    if bars[0] != rows.len() - 2 {
        return Some(format!(
            "status bar at row {} of {}, so {} blank row(s) under the command \
             line:\n{}",
            bars[0],
            rows.len(),
            rows.len() - 2 - bars[0],
            numbered(&rows)
        ));
    }
    None
}

/// Recovery keeps the terminal's origin, not a guessed bottom row. Furniture
/// must remain together and visible, with no stale status in native history.
fn live_frame(vt: &harness::vt::Vt) -> bool {
    let rows = vt.rows();
    let Some(status) = rows.iter().position(|row| row.contains('')) else {
        return false;
    };
    vt.transcript().iter().filter(|row| row.contains('')).count() == 1
        // A tall draft can crop the first row (and its `>` marker). The caret
        // still belongs to a visible editor row above the single status bar.
        && vt.cy < status
        && (rows[vt.cy].is_empty()
            || rows[vt.cy].starts_with('>')
            || rows[vt.cy].starts_with("  "))
        && status + 1 < rows.len()
        && rows[status + 2..].iter().all(String::is_empty)
}

fn numbered(rows: &[String]) -> String {
    rows.iter()
        .enumerate()
        .map(|(i, r)| format!("{i:>2}|{r}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Pump until `done`, checking the invariant on every frame that stayed still
/// long enough for a person to see it.
///
/// Settled frames only: a repaint is several writes, and a test that judges the
/// screen in the middle of one is testing the order of escape sequences rather
/// than what the terminal shows. A frame nothing followed for a whole poll
/// interval is a frame the user looked at.
fn watch(pty: &mut harness::Pty, done: impl Fn(&harness::vt::Vt) -> bool) -> Vec<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut faults: Vec<String> = Vec::new();
    let mut settled = false;
    loop {
        if settled {
            if let Some(fault) = misplaced(&pty.vt)
                && !faults.contains(&fault)
            {
                faults.push(fault);
            }
            if done(&pty.vt) {
                return faults;
            }
        }
        if std::time::Instant::now() >= deadline {
            panic!(
                "timed out waiting for the turn to finish\n{}\n--- faults ---\n{}",
                pty.vt.screen(),
                faults.join("\n")
            );
        }
        // No bytes for a whole interval: nothing is mid-repaint.
        settled = !pty.pump(Duration::from_millis(20));
    }
}

/// The report, on a full screen, with a colon command open — which is where it
/// was noticed, because the command line is the last row of the region and so
/// the first thing a region that moves takes with it.
#[test]
fn a_turn_does_not_walk_the_command_line_up_and_down_the_screen() {
    let mut pty = Session::new(&a_busy_turn()).size(50, 14).start();

    // Fill the screen first: with free rows below the region there is nothing
    // to walk into and the bug hides.
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.rows().iter().any(|r| r.contains("TOOLCLL")));
    pty.type_text(":q");

    let faults = watch(&mut pty, |vt| {
        vt.rows().iter().any(|r| r.contains("WAITING"))
            && vt.transcript().iter().any(|r| r.contains("All done."))
    });

    assert!(
        faults.is_empty(),
        "the region moved during the turn:\n\n{}",
        faults.join("\n\n")
    );
    // And the command survived every one of those repaints intact.
    assert_eq!(pty.vt.row(13), ":q", "{}", pty.vt.screen());
}

/// The same turn with the prompt in its ordinary state, so the thing that must
/// not move is the prompt itself.
#[test]
fn a_turn_does_not_walk_the_prompt_up_and_down_the_screen() {
    let mut pty = Session::new(&a_busy_turn()).size(60, 12).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.rows().iter().any(|r| r.contains("TOOLCLL")));
    // Typed while the turn runs, so a region that moves moves this with it.
    pty.type_text("and after that");

    let faults = watch(&mut pty, |vt| {
        vt.rows().iter().any(|r| r.contains("WAITING"))
            && vt.transcript().iter().any(|r| r.contains("All done."))
    });

    assert!(
        faults.is_empty(),
        "the region moved during the turn:\n\n{}",
        faults.join("\n\n")
    );
    assert_eq!(pty.vt.typed(), "and after that", "{}", pty.vt.screen());
    assert_eq!(
        pty.vt.prompt(),
        Some(9),
        "the prompt is not where the region's shape says it is:\n{}",
        pty.vt.screen()
    );
}

/// Three tools finishing one at a time is three shrinks in a row, each of which
/// used to move the status bar up a row before the pair it committed pushed it
/// back down. Every result still has to reach the transcript, in order, with the
/// call it answers.
#[test]
fn tools_finishing_one_at_a_time_leave_the_region_where_it_was() {
    let mut pty = Session::new(&a_busy_turn()).size(50, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    let faults = watch(&mut pty, |vt| {
        vt.transcript().iter().any(|r| r.contains("slept 900ms"))
    });

    assert!(
        faults.is_empty(),
        "the region moved as the tools finished:\n\n{}",
        faults.join("\n\n")
    );
    let seen = pty.vt.transcript();
    for ms in [700, 1100, 1500, 900] {
        assert!(
            seen.iter().any(|r| r.contains(&format!("slept {ms}ms"))),
            "no result for the {ms}ms call:\n{seen:#?}"
        );
    }
}

/// And when it is all over the region is still against the bottom, with the
/// whole conversation above it and no band of black anywhere.
#[test]
fn the_screen_is_flush_when_the_turn_ends() {
    let mut pty = Session::new(&a_busy_turn()).size(50, 14).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.rows().iter().any(|r| r.contains("WAITING"))
            && vt.transcript().iter().any(|r| r.contains("All done."))
    });

    let rows = pty.vt.rows();
    assert!(
        misplaced(&pty.vt).is_none(),
        "{}",
        misplaced(&pty.vt).unwrap()
    );
    assert_eq!(rows[rows.len() - 1], "", "{}", numbered(&rows));
    assert_eq!(pty.vt.prompt(), Some(rows.len() - 3), "{}", numbered(&rows));
    // Nothing of the turn was lost to a resize on the way.
    let seen = pty.vt.transcript();
    for word in ["Here is what I am", "One more look", "All done."] {
        assert!(
            seen.iter().any(|r| r.contains(word)),
            "{word:?} is not in the transcript:\n{seen:#?}"
        );
    }
}

#[test]
fn a_table_longer_than_the_live_region_lands_whole() {
    let mut answer = String::from("| who | year |\\n|-----|------|\\n");
    let cast = [
        ("Kirby", 1992),
        ("Dedede", 1992),
        ("Meta Knight", 1993),
        ("Marx", 1996),
        ("Magolor", 2011),
        ("Taranza", 2014),
        ("Susie", 2016),
        ("Elfilin", 2022),
    ];
    for (who, year) in cast {
        answer.push_str(&format!("| {who} | {year} |\\n"));
    }
    answer.push_str("\\nthat is the roster.");
    let script = format!(
        r#"{{"window":200000,"steps":[{{"text":"{answer}","chunk":6,"usage":{{"input":100,"output":10}}}}]}}"#
    );
    let mut pty = Session::new(&script).size(40, 24).start();

    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "that is the roster."));

    let seen = pty.vt.transcript();
    let at = |needle: &str| {
        let hits: Vec<usize> = seen
            .iter()
            .enumerate()
            .filter(|(_, r)| r.contains(needle))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(hits.len(), 1, "{needle:?} appears {hits:?}:\n{seen:#?}");
        hits[0]
    };
    // The header, its rule, and every row, in order and exactly once.
    let header = at("who");
    assert!(seen[header + 1].starts_with('─'), "{:?}", seen[header + 1]);
    let mut last = header;
    for (who, _) in cast {
        let row = at(who);
        assert!(row > last, "{who} is out of order:\n{seen:#?}");
        last = row;
    }
    assert!(
        !seen.iter().any(|r| r.contains("more rows")),
        "a live-region marker reached the transcript:\n{seen:#?}"
    );
}

#[test]
fn resizing_an_incrementally_streamed_table_rebuilds_without_repeating_rows() {
    let mut answer = String::from("| Record | Description |\n| --- | --- |\n");
    for index in 0..30 {
        answer.push_str(&format!(
            "| row-{index:02} | detail {} |\n",
            "long ".repeat(index % 5 + 1)
        ));
    }
    answer.push_str("\nFinished streaming table.");
    let script = serde_json::json!({"steps": [{
        "text": answer, "chunk": 12, "delta_delay_ms": 20
    }]})
    .to_string();
    let mut pty = Session::new(&script).size(40, 12).start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.sync_depth == 0 && vt.transcript().iter().any(|row| row.contains("row-03"))
    });
    assert!(pty.vt.status().contains("PROVIDR"));
    pty.resize(80, 20);
    pty.until_volatile(|vt| vt.transcript().iter().any(|row| row.contains("row-12")));
    pty.resize(54, 16);
    pty.until(|vt| {
        vt.status().contains("WAITING")
            && vt
                .transcript()
                .iter()
                .any(|row| row == "Finished streaming table.")
    });
    let transcript = pty.vt.transcript();
    assert_eq!(
        transcript
            .iter()
            .filter(|row| row.contains("Record"))
            .count(),
        1
    );
    for index in 0..30 {
        let record = format!("row-{index:02}");
        assert_eq!(
            transcript
                .iter()
                .filter(|row| row.contains(&record))
                .count(),
            1,
            "{record} missing or repeated:\n{}",
            numbered(&transcript)
        );
    }
    assert!(!transcript.iter().any(|row| row.contains("more rows")));
}

#[test]
fn manual_session_name_is_local_and_visible_in_the_catalog_picker() {
    let mut pty = Session::new(&says("must not be called"))
        .size(80, 20)
        .session()
        .start();
    pty.type_text(":name cache investigation");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("session named: cache investigation"))
    });
    pty.send(key::CTRL_S);
    pty.until_volatile(|vt| {
        vt.screen().contains("Resume session") && vt.rows().iter().any(|row| row.contains('❯'))
    });
    assert!(
        pty.vt
            .rows()
            .iter()
            .any(|row| row.contains("cache investigation")),
        "{:#?}",
        pty.vt.rows()
    );
    assert!(
        pty.vt.rows().iter().any(|row| row.contains(".jsonl")),
        "selected journal path is missing from the preview"
    );
    // `/` fuzzy-searches names; letters are literal, not navigation.
    pty.type_text("/cqinv");
    pty.until_volatile(|vt| {
        vt.screen().contains("/ cqinv▏") && vt.screen().contains("No matching")
    });
    pty.send(b"\x7f\x7f\x7f\x7f");
    pty.type_text("inv");
    pty.until_volatile(|vt| {
        vt.screen().contains("/ cinv▏")
            && vt.screen().contains("1 of 1 named session match")
            && vt
                .rows()
                .iter()
                .any(|row| row.contains("❯ ● cache investigation"))
    });
    pty.send(key::ESC); // clears the search, stays in the panel
    pty.until_volatile(|vt| vt.screen().contains("Newest first"));
    pty.send(key::ESC);
    pty.until_volatile(|vt| vt.prompt().is_some());
    assert!(
        !pty.vt
            .transcript()
            .iter()
            .any(|row| row.contains("must not be called"))
    );
}

#[test]
fn bare_name_command_lets_the_model_name_the_session_without_a_turn() {
    let script = r#"{"window":200000,"steps":[
        {"text":"The eviction path drops hot keys.","usage":{"input":100,"output":10}},
        {"text":"{\"name\": \"Cache eviction bug\"}","usage":{"input":120,"output":5}}
    ]}"#;
    let mut pty = Session::new(script).size(80, 20).session().start();
    pty.type_text("why are hot keys evicted?");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row.contains("drops hot keys"))
            && vt.prompt().is_some()
    });
    pty.type_text(":name");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("Cache eviction bug"));
    assert!(
        !pty.vt
            .transcript()
            .iter()
            .any(|row| row.contains("\"name\"")),
        "the naming reply reached the transcript:\n{:#?}",
        pty.vt.transcript()
    );
    pty.send(key::CTRL_S);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains("❯ ● Cache eviction bug"))
    });
    pty.send(key::ESC);
    pty.until_volatile(|vt| vt.prompt().is_some());
}

#[test]
fn jsonl_backend_supports_the_picker_and_reports_unsupported_naming_locally() {
    let mut pty = Session::new(&says("must not be called"))
        .size(110, 12)
        .session()
        .storage("jsonl")
        .storage("jsonl")
        .start();
    pty.type_text(":name not saved");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.diagnostics_badge().as_deref() == Some("! 1"));
    assert!(
        !pty.vt
            .transcript()
            .join("\n")
            .contains("use --storage sqlite-jsonl")
    );
    pty.send(key::CTRL_W);
    pty.until_volatile(|vt| {
        vt.screen().contains("Diagnostics") && vt.screen().contains("use --storage sqlite-jsonl")
    });
    pty.send(key::ESC);
    pty.until_volatile(|vt| vt.prompt().is_some());
    assert!(
        !pty.vt.status().contains("not saved"),
        "failed rename was not rolled back"
    );
    pty.send(key::CTRL_S);
    pty.until_volatile(|vt| {
        vt.screen().contains("Resume session") && vt.rows().iter().any(|row| row.contains('❯'))
    });
    assert!(
        pty.vt.rows().iter().any(|row| row.contains(".jsonl")),
        "{:#?}",
        pty.vt.rows()
    );
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.prompt().is_some());
    assert!(
        !pty.vt
            .transcript()
            .iter()
            .any(|row| row.contains("must not be called"))
    );
}

/// Observe every presentable frame, including mutations outside synchronized
/// updates. A settled-screen assertion cannot see a table header briefly erased
/// during live-region growth, nor a stale copy repainted after it was committed.
#[test]
fn streamed_table_rows_and_status_survive_every_presented_frame() {
    for (width, height, chunk) in [(40, 10, 9), (64, 18, 15), (96, 24, 37)] {
        let mut answer = String::from("| Heading | Value |\n| --- | --- |\n");
        for i in 0..24 {
            answer.push_str(&format!(
                "| record-{i:02} | {} |\n",
                "detail ".repeat(i % 4 + 1)
            ));
        }
        answer.push_str("\n\nTable complete.\n\nFinal paragraph.");
        let script = serde_json::json!({"window": 200000, "steps": [{
            "text": answer, "chunk": chunk, "delta_delay_ms": 20,
            "usage": {"input": 100, "output": 100}
        }]})
        .to_string();
        let mut pty = Session::new(&script).size(width, height).start();
        pty.type_text("go");
        pty.until_volatile(|vt| vt.typed() == "go");
        pty.vt.capture_frames = true;
        pty.vt.scrollback_ring = width == 40;
        pty.send(key::ENTER);
        pty.until(|vt| {
            vt.status().contains("WAITING")
                && vt.transcript().iter().any(|row| row == "Final paragraph.")
        });
        let mut saw_header = false;
        for (i, frame) in pty.vt.frames.iter().enumerate() {
            let headers = frame.iter().filter(|row| row.contains("Heading")).count();
            if headers > 0 {
                saw_header = true;
            }
            if saw_header {
                assert_eq!(
                    headers,
                    1,
                    "table header vanished or duplicated in presented frame {i}:\n{}",
                    numbered(frame)
                );
            }
            assert!(
                !frame.iter().any(|row| row.contains("more rows")),
                "completed table rows collapsed in presented frame {i}:\n{}",
                numbered(frame)
            );
            let statuses: Vec<_> = frame
                .iter()
                .enumerate()
                .filter(|(_, row)| row.contains(''))
                .collect();
            assert_eq!(
                statuses.len(),
                1,
                "status vanished or entered scrollback in frame {i}:\n{}",
                numbered(frame)
            );
            assert_eq!(
                statuses[0].0,
                frame.len() - 2,
                "status moved off the bottom in frame {i}:\n{}",
                numbered(frame)
            );
        }
        assert!(saw_header);
        let transcript = pty.vt.transcript();
        assert_eq!(
            transcript
                .iter()
                .filter(|row| row.contains("Heading"))
                .count(),
            1
        );
        for index in 0..24 {
            let record = format!("record-{index:02}");
            assert_eq!(
                transcript
                    .iter()
                    .filter(|row| row.contains(&record))
                    .count(),
                1,
                "{record} missing or duplicated:\n{}",
                numbered(&transcript)
            );
        }
        assert!(
            pty.vt.frames.len() > 10,
            "did not exercise streaming paints"
        );
        assert_eq!(
            pty.vt.nested_sync_begins, 0,
            "terminal synchronization cannot nest on the wire"
        );
    }
}

#[test]
fn delivery_panel_tracks_submission_without_repeating_a_queued_message() {
    let script = r#"{"steps":[
        {"delay_ms":2000,"text":"first response"},
        {"text":"correction received"}
    ]}"#;
    let mut pty = Session::new(script).session().size(120, 24).start();
    pty.type_text("start");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("PROVIDR"));
    pty.type_text("unique queued correction");
    pty.send(key::ENTER);
    pty.type_text(":delivery");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.screen().contains("Input delivery"));
    let screen = pty.vt.screen();
    assert!(screen.contains("unique queued correction"), "{screen}");
    assert!(screen.contains("non-yieldable"), "{screen}");
    assert!(screen.contains("not a read receipt"), "{screen}");
    pty.until_volatile(|vt| vt.screen().contains("request #2 (not a read receipt)"));
    assert!(!pty.vt.screen().contains("unique queued correction"));
    pty.send(key::ESC);
    pty.until_volatile(|vt| {
        vt.status().contains("WAITING") && vt.screen().contains("correction received")
    });
    assert_eq!(
        pty.vt
            .transcript()
            .iter()
            .filter(|row| row.contains("unique queued correction"))
            .count(),
        1
    );
}

#[test]
fn each_shortcut_panel_has_a_blue_headline_and_restores_one_status_after_resize() {
    let mut pty = Session::new(&says("unused"))
        .size(90, 20).session().kitty()
        .config("version: 1\nmcp:\n  docs:\n    enabled: false\n    stdio:\n      command: offline-fixture\n")
        .resume((0..50).map(|i| bruh_core::Item::assistant(format!("anchor-{i:02}"))).collect())
        .start();
    let draft = "alpha bravo charlie delta echo foxtrot golf hotel india juliet kilo lima";
    pty.type_text(draft);
    pty.until_volatile(|vt| vt.typed() == draft);
    for (shortcut, title) in [
        (key::CTRL_S, "Resume session"),
        (key::CTRL_P, "Choose model"),
        (key::CTRL_M, "Manage MCP servers"),
        (key::CTRL_H, "Computers"),
        (key::CTRL_W, "Diagnostics"),
        (key::CTRL_R, "Tool outputs"),
    ] {
        for (width, height) in [(18, 5), (1, 1), (120, 28), (38, 9)] {
            pty.send(shortcut);
            pty.until_volatile(|vt| vt.rows().iter().any(|row| row.contains(title)));
            let heading = pty
                .vt
                .rows()
                .iter()
                .position(|row| row.contains(title))
                .unwrap();
            assert_eq!(
                pty.vt.style_of(heading),
                (Some(6), false, true, false),
                "headline for {title}"
            );
            pty.resize(width, height);
            pty.pump_for(Duration::from_millis(60));
            pty.resize(90, 20);
            pty.until_volatile(|vt| {
                vt.size() == (90, 20) && vt.rows().iter().any(|row| row.contains(title))
            });
            pty.send(shortcut); // the same shortcut dismisses its own panel
            pty.until_volatile(|vt| vt.prompt() == Some(17) && vt.typed() == draft);
            let history = pty.vt.transcript();
            assert_eq!(
                history.iter().filter(|row| row.contains("WAITING")).count(),
                1,
                "{title} {width}×{height}:\n{}",
                numbered(&history)
            );
            assert_eq!(
                history
                    .iter()
                    .filter(|row| row.contains("alpha bravo"))
                    .count(),
                1,
                "draft entered scrollback"
            );
            for i in 0..50 {
                assert_eq!(
                    history
                        .iter()
                        .filter(|row| *row == &format!("anchor-{i:02}"))
                        .count(),
                    1,
                    "lost anchor-{i:02}"
                );
            }
        }
    }
}

#[test]
fn diagnostics_panel_shortcut_and_command_preserve_the_draft_and_caret() {
    let mut pty = Session::new(&says("must not be called"))
        .size(100, 20)
        .start();
    pty.type_text("draft to keep");
    pty.send(key::LEFT);
    pty.send(key::LEFT);
    pty.until(|vt| vt.typed() == "draft to keep" && vt.cx == 13);
    let original_caret = caret(&pty);
    assert!(pty.vt.diagnostics_badge().is_none());
    for close in [key::ESC, b"q".as_slice(), key::CTRL_W] {
        pty.send(key::CTRL_W);
        pty.until_volatile(|vt| vt.screen().contains("Diagnostics"));
        pty.resize(1, 1);
        pty.pump_for(Duration::from_millis(60));
        pty.resize(100, 20);
        pty.until_volatile(|vt| vt.size() == (100, 20) && vt.screen().contains("Diagnostics"));
        pty.send(close);
        pty.until(|vt| vt.prompt().is_some() && vt.typed() == "draft to keep");
        assert_eq!(caret(&pty), original_caret);
    }
    pty.type_text("X");
    pty.until(|vt| vt.typed() == "draft to keXep");
    pty.send(key::CTRL_E);
    pty.send(key::CTRL_U);
    pty.type_text(":diagnostics");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.screen().contains("Diagnostics"));
    pty.send(b"q");
    pty.until(|vt| vt.prompt().is_some() && vt.typed().is_empty());
    assert_eq!(caret(&pty), (2, pty.vt.prompt().unwrap()));
    assert!(
        !pty.vt
            .transcript()
            .join("\n")
            .contains("must not be called")
    );
}

#[test]
fn a_lone_key_arriving_with_a_resize_never_needs_a_second_key_to_wake_it() {
    let mut pty = Session::new(&says("unused")).size(80, 20).start();
    let mut draft = String::new();
    for i in 0..64 {
        pty.resize(80 + i % 2, 20 + i % 3);
        draft.push('x');
        pty.type_text("x");
        // No further input or resize may release this key. In particular, do
        // not batch the draft: another write would hide a lost readiness edge.
        pty.until_volatile(|vt| vt.typed() == draft);
    }
}

#[test]
fn panel_vim_and_arrow_navigation_and_q_work_through_the_real_keyboard() {
    let mut pty = Session::new(&says("unused"))
        .size(120, 24).session().kitty()
        .config("version: 1\nmcp:\n  docs:\n    enabled: false\n    stdio:\n      command: offline-fixture\n  weather:\n    enabled: false\n    stdio:\n      command: offline-fixture\n")
        .start();
    // Something to resume at the end: a fresh session is saved from its first
    // conversation, not at launch.
    pty.type_text("hello");
    pty.send(key::ENTER);
    pty.until(|vt| vt.rows().iter().any(|r| r == "unused") && vt.prompt().is_some());
    pty.type_text("draft qhjkl");
    pty.until_volatile(|vt| vt.typed() == "draft qhjkl");
    for (shortcut, title) in [
        (key::CTRL_S, "Resume session"),
        (key::CTRL_P, "Choose model"),
        (key::CTRL_M, "Manage MCP servers"),
    ] {
        for close in [b"q".as_slice(), b"h", key::LEFT, key::ESC] {
            pty.send(shortcut);
            pty.until_volatile(|vt| vt.screen().contains(title));
            pty.send(close);
            pty.until_volatile(|vt| vt.prompt().is_some() && vt.typed() == "draft qhjkl");
        }
    }
    for (up, down, back, select) in [
        (
            b"k".as_slice(),
            b"j".as_slice(),
            b"h".as_slice(),
            b"l".as_slice(),
        ),
        (key::UP, key::DOWN, key::LEFT, key::RIGHT),
        (key::UP, key::DOWN, key::ESC, key::ENTER),
    ] {
        pty.send(key::CTRL_M);
        pty.until_volatile(|vt| vt.screen().contains("Manage MCP servers"));
        pty.send(down);
        pty.until_volatile(|vt| {
            vt.rows()
                .iter()
                .any(|row| row.contains('❯') && row.contains("weather"))
        });
        pty.send(up);
        pty.until_volatile(|vt| {
            vt.rows()
                .iter()
                .any(|row| row.contains('❯') && row.contains("docs"))
        });
        pty.send(select);
        pty.until_volatile(|vt| vt.screen().contains("docs MCP Server"));
        pty.send(back);
        pty.until_volatile(|vt| vt.screen().contains("Manage MCP servers"));
        pty.send(select);
        pty.until_volatile(|vt| vt.screen().contains("docs MCP Server"));
        pty.send(b"q");
        pty.until_volatile(|vt| vt.prompt().is_some() && vt.typed() == "draft qhjkl");

        pty.send(key::CTRL_P);
        pty.until_volatile(|vt| vt.screen().contains("Choose model"));
        pty.send(select);
        pty.until_volatile(|vt| {
            vt.screen().contains("model · mock")
                && vt
                    .rows()
                    .iter()
                    .any(|row| row.contains('❯') && row.contains("mock-1"))
        });
        pty.send(select);
        pty.until_volatile(|vt| vt.screen().contains("effort · mock/"));
        pty.send(back);
        pty.until_volatile(|vt| {
            vt.screen().contains("model · mock")
                && vt
                    .rows()
                    .iter()
                    .any(|row| row.contains('❯') && row.contains("mock-1"))
        });
        pty.send(select);
        pty.until_volatile(|vt| vt.screen().contains("effort · mock/"));
        pty.send(b"q");
        pty.until_volatile(|vt| vt.prompt().is_some() && vt.typed() == "draft qhjkl");
    }
    // Selecting a session really resumes it; test all forward aliases too.
    for select in [b"l".as_slice(), key::RIGHT, key::ENTER] {
        pty.send(key::CTRL_S);
        pty.until_volatile(|vt| {
            vt.screen().contains("Resume session") && vt.rows().iter().any(|row| row.contains('❯'))
        });
        pty.send(select);
        pty.until_volatile(|vt| {
            vt.prompt().is_some()
                && vt
                    .transcript()
                    .iter()
                    .any(|row| row.starts_with("session  "))
        });
    }
}

#[test]
fn status_and_title_session_name_follow_resume_rename_and_unset() {
    use bruh_core::session_store::SessionStore;
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".bruh");
    let store = bruh_session_store::LocalStore::new(&root).unwrap();
    let named = root.join("sessions/a-named.jsonl");
    let unnamed = root.join("sessions/z-unnamed.jsonl");
    let meta = bruh_core::session::Meta {
        provider: bruh_core::provider::ProviderId::default_instance("mock"),
        model: "mock-1".into(),
        cwd: home.path().display().to_string(),
    };
    drop(store.create(&named, &meta).unwrap());
    store.rename(&named, 0, Some("existing label")).unwrap();
    drop(store.create(&unnamed, &meta).unwrap());
    let script = home.path().join("script.json");
    std::fs::write(&script, says("must not be called")).unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_bruh"));
    command
        .args([
            "--provider",
            "mock/default",
            "--no-browser",
            "--no-desktop",
            "--no-context-files",
            "--resume",
        ])
        .arg(&named)
        .env("HOME", home.path())
        // A daemon on this machine must not adopt the test's session.
        .env_remove("XDG_RUNTIME_DIR")
        .env("TERM", "xterm-256color")
        .env("LANG", "C.UTF-8")
        .env(bruh_core::mock::SCRIPT_ENV, script)
        .current_dir(home.path());
    let mut pty = harness::Pty::spawn(command, 140, 20).unwrap();
    pty.until_volatile(|vt| vt.status().contains("existing label · ~"));
    pty.type_text(":name updated label");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("updated label · ~"));
    assert!(!pty.vt.status().contains("existing label"));
    pty.type_text(":name -");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.screen().contains("session name cleared") && !vt.status().contains("updated label")
    });
    let no_name = pty.vt.status();
    pty.type_text(":name restored label");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("restored label · ~"));
    pty.send(key::CTRL_S);
    pty.until_volatile(|vt| {
        vt.screen().contains("Resume session") && vt.rows().iter().any(|row| row.contains('❯'))
    });
    pty.send(key::UP);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains('❯') && row.contains("z-unnamed"))
    });
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.prompt().is_some() && vt.status() == no_name);
    pty.send(key::CTRL_S);
    pty.until_volatile(|vt| {
        vt.screen().contains("Resume session") && vt.rows().iter().any(|row| row.contains('❯'))
    });
    pty.send(key::DOWN);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains('❯') && row.contains("restored label"))
    });
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("restored label · ~"));
    let written = pty.written();
    let titles: Vec<_> = written
        .split("\x1b]2;")
        .skip(1)
        .map(|part| part.split('\x07').next().unwrap())
        .collect();
    assert_eq!(
        titles,
        [
            "existing label - bruh",
            "updated label - bruh",
            "bruh",
            "restored label - bruh",
            "bruh",
            "restored label - bruh",
        ]
    );
    assert_eq!(written.matches("\x1b[22;2t").count(), 1);
    assert!(
        !pty.vt
            .transcript()
            .iter()
            .any(|row| row.contains("must not be called"))
    );
}

#[test]
fn tool_output_viewer_keeps_compact_previews_scrollback_and_drafts_for_live_and_resumed_results() {
    const END: &[u8] = b"\x1b[F";
    const TAIL: &str = "viewer-tail-marker";
    let output =
        serde_json::json!({"payload": format!("{}{TAIL}", "x".repeat(20_000))}).to_string();
    let args =
        serde_json::json!({"command": "printf '%s' \"$(cat compact-output.json)\""}).to_string();
    let script = serde_json::json!({"steps": [
        {"calls": [{"id": "compact", "name": "bash", "args": args}]},
        {"text": "Output inspected."}
    ]})
    .to_string();
    let root = Session::directory();
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("compact-output.json"), &output).unwrap();

    for resumed in [false, true] {
        let mut items: Vec<_> = (0..40)
            .map(|index| bruh_core::Item::assistant(format!("earlier checkpoint {index:02}")))
            .collect();
        if resumed {
            items.extend([
                bruh_core::Item::ToolCall {
                    id: "compact".into(),
                    name: "bash".into(),
                    args: args.clone(),
                    opaque: None,
                },
                bruh_core::Item::ToolResult {
                    id: "compact".into(),
                    output: output.clone(),
                    output_kind: Default::default(),
                    metadata: Default::default(),
                    elapsed: None,
                    is_error: false,
                    presentation: None,
                    synthetic: None,
                    images: Vec::new(),
                },
                bruh_core::Item::assistant("Output inspected."),
            ]);
        }
        let mut pty = Session::new(&script).resume(items).size(140, 22).start();
        if !resumed {
            pty.type_text("show compact output");
            pty.send(key::ENTER);
        }
        pty.until(|vt| {
            vt.status().contains("WAITING")
                && vt.transcript().iter().any(|row| row == "Output inspected.")
        });
        let transcript = pty.vt.transcript();
        let preview = transcript
            .iter()
            .find_map(|row| row.strip_prefix(r#"  ⎿ {"payload":""#))
            .unwrap_or_else(|| {
                panic!("compact JSON preview missing, resumed={resumed}: {transcript:#?}")
            });
        assert_eq!(
            preview,
            format!("{}…", "x".repeat(107)),
            "resumed={resumed}"
        );
        assert!(
            transcript
                .iter()
                .any(|row| row.contains("Ctrl-R for full output"))
        );
        assert!(!transcript.iter().any(|row| row.contains(TAIL)));
        assert!(
            pty.vt
                .scrollback
                .iter()
                .any(|row| row == "earlier checkpoint 00")
        );

        pty.type_text("draft survives the output viewer");
        pty.until(|vt| vt.typed() == "draft survives the output viewer");
        let primary = pty.vt.transcript();
        let scrollback = pty.vt.scrollback.clone();
        let clears = pty.vt.history_clears;
        pty.send(key::CTRL_R);
        pty.until(|vt| vt.modes.contains(&1049) && vt.screen().contains("Tool outputs"));
        assert!(pty.vt.screen().contains("1 / 1 · bash"));
        assert!(!pty.vt.screen().contains(TAIL));
        pty.send(END);
        pty.until(|vt| vt.screen().contains(TAIL));
        assert_eq!(
            pty.vt.scrollback, scrollback,
            "viewer polluted primary scrollback"
        );
        pty.send(key::CTRL_R);
        pty.until(|vt| {
            !vt.modes.contains(&1049)
                && vt.typed() == "draft survives the output viewer"
                && vt.status().contains("WAITING")
        });
        assert_eq!(
            pty.vt.history_clears, clears,
            "viewer cleared primary scrollback"
        );
        assert_eq!(pty.vt.scrollback, scrollback, "resumed={resumed}");
        assert_eq!(pty.vt.transcript(), primary, "resumed={resumed}");
    }
}

#[test]
fn shortcut_panels_keep_provider_and_tools_running_without_painting_over_the_panel() {
    for (shortcut, title) in [
        (key::CTRL_P, "Choose model"),
        (key::CTRL_K, "Skills"),
        (key::CTRL_M, "Manage MCP servers"),
        (key::CTRL_H, "Computers"),
        (key::CTRL_S, "Resume session"),
        (key::CTRL_W, "Diagnostics"),
        (key::CTRL_R, "Tool outputs"),
    ] {
        let script = r#"{"window":200000,"steps":[
            {"delay_ms":600,"text":"prose behind the panel","calls":[
                {"id":"progress","name":"bash","args":"{\"command\":\"printf progressed > panel-progress\"}"}
            ]},
            {"text":"answer behind the panel"}
        ]}"#;
        let root = Session::directory();
        let marker = root.join("panel-progress");
        let _ = std::fs::remove_file(&marker);
        let mut pty = Session::new(script)
            .session()
            .kitty()
            .size(100, 20)
            .resume(vec![
                bruh_core::Item::user("old question"),
                bruh_core::Item::assistant("old answer"),
            ])
            .start();
        pty.type_text("go");
        pty.send(key::ENTER);
        pty.until_volatile(|vt| vt.status().contains("PROVIDR"));
        pty.type_text("draft survives");
        pty.send(shortcut);
        pty.until_volatile(|vt| vt.screen().contains(title));
        pty.resize(70, 18);
        // The next provider request must finish and be journalled without
        // closing the panel. Merely letting a spawned tool finish is not enough.
        pty.until_volatile(|vt| {
            vt.screen().contains(title)
                && marker.exists()
                && std::fs::read_to_string(Session::resume_journal())
                    .unwrap_or_default()
                    .contains("answer behind the panel")
        });
        assert!(
            !pty.vt.screen().contains("answer behind the panel"),
            "transcript painted over {title}"
        );
        pty.send(shortcut);
        pty.until(|vt| {
            vt.typed() == "draft survives"
                && vt
                    .transcript()
                    .iter()
                    .any(|row| row == "answer behind the panel")
        });
        let transcript = pty.vt.transcript();
        for line in ["prose behind the panel", "answer behind the panel"] {
            assert_eq!(
                transcript.iter().filter(|row| row.as_str() == line).count(),
                1,
                "{title}: {transcript:?}"
            );
        }
        assert!(!transcript.iter().any(|row| row.contains("interrupted")));
        assert_eq!(
            transcript
                .iter()
                .filter(|row| row.contains("WAITING"))
                .count(),
            1
        );
    }
}

#[test]
fn escape_from_each_panel_during_tools_closes_only_the_panel() {
    for (shortcut, title) in [
        (key::CTRL_P, "Choose model"),
        (key::CTRL_K, "Skills"),
        (key::CTRL_M, "Manage MCP servers"),
        (key::CTRL_H, "Computers"),
        (key::CTRL_S, "Resume session"),
        (key::CTRL_W, "Diagnostics"),
        (key::CTRL_R, "Tool outputs"),
    ] {
        let script = r#"{"window":200000,"steps":[
            {"calls":[{"id":"held","name":"sleep","args":"{\"ms\":1500}"}]},
            {"text":"tool loop completed"}
        ]}"#;
        let mut pty = Session::new(script).session().kitty().size(100, 20).start();
        pty.type_text("go");
        pty.send(key::ENTER);
        pty.until_volatile(|vt| vt.status().contains("TOOLCLL"));
        pty.type_text("kept draft");
        pty.send(shortcut);
        pty.until_volatile(|vt| vt.screen().contains(title));
        pty.resize(80, 18);
        pty.until_volatile(|vt| vt.screen().contains(title) && vt.size() == (80, 18));
        pty.send(key::ESC);
        pty.until_volatile(|vt| vt.typed() == "kept draft" && vt.status().contains("TOOLCLL"));
        pty.until(|vt| {
            vt.transcript()
                .iter()
                .any(|row| row == "tool loop completed")
        });
        assert!(
            !pty.vt
                .transcript()
                .iter()
                .any(|row| row.contains("interrupted")),
            "{title}"
        );
    }
}

#[test]
fn model_picker_queues_its_selection_during_compaction_and_skills_can_stay_open() {
    let script = r#"{"window":200000,"models":["mock-2"],"efforts":["low","high"],"steps":[
        {"text":"checkpoint while browsing","delay_ms":3000}
    ]}"#;
    let mut pty = Session::new(script)
        .session()
        .size(110, 20)
        .resume(vec![
            bruh_core::Item::user("old question"),
            bruh_core::Item::assistant("old answer"),
            bruh_core::Item::user("latest question"),
            bruh_core::Item::assistant("latest answer"),
        ])
        .start();
    pty.type_text(":compact");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.screen().contains("compacting…"));
    pty.type_text("draft kept");
    pty.send(key::CTRL_P);
    pty.until_volatile(|vt| vt.screen().contains("Choose model"));
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.screen().contains("model · mock") && vt.screen().contains("mock-2"));
    pty.send(key::DOWN);
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.screen().contains("effort · mock/mock-2") && vt.screen().contains("high")
    });
    pty.send(key::DOWN);
    pty.send(key::DOWN);
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.typed() == "draft kept"
            && vt.status().contains("mock/mock-2 (pending)")
            && vt.status().contains("high (pending)")
            && vt
                .screen()
                .contains("model mock/mock-2 · effort high (queued)")
    });
    pty.send(key::CTRL_K);
    pty.until_volatile(|vt| vt.screen().contains("Skills"));
    pty.until_volatile(|vt| {
        vt.screen().contains("Skills")
            && std::fs::read_to_string(Session::resume_journal())
                .unwrap_or_default()
                .contains("\"kind\":\"compacted\"")
    });
    pty.send(key::CTRL_K);
    pty.until(|vt| {
        vt.typed() == "draft kept"
            && vt.status().contains("mock/mock-2")
            && vt.status().contains("high")
            && !vt.status().contains("(pending)")
            && vt.diagnostics_badge().is_some()
    });
    let transcript = pty.vt.transcript();
    assert_eq!(
        transcript
            .iter()
            .filter(|row| row.contains("compacted history:"))
            .count(),
        1
    );
    assert!(!transcript.iter().any(|row| row.contains("script ran out")));
    assert!(
        !transcript
            .iter()
            .any(|row| row.contains("configuration selection:"))
    );
    pty.send(key::CTRL_W);
    pty.until(|vt| {
        vt.screen().contains("Diagnostics")
            && vt
                .screen()
                .contains("configuration selection: restart required:")
    });
}

#[test]
fn session_picker_queues_the_switch_until_the_current_tool_loop_finishes() {
    use bruh_core::session_store::SessionStore;
    let script = r#"{"window":200000,"steps":[
        {"calls":[{"id":"held","name":"sleep","args":"{\"ms\":1800}"}]},
        {"text":"old loop finished before switching"}
    ]}"#;
    let root = Session::directory();
    let mut pty = Session::new(script)
        .session()
        .size(110, 22)
        .resume(vec![
            bruh_core::Item::user("old question"),
            bruh_core::Item::assistant("old answer"),
        ])
        .start();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("TOOLCLL"));
    let store = bruh_session_store::LocalStore::new(&root.join(".bruh")).unwrap();
    // In the session directory, which is what the host's picker lists.
    let target = root.join(".bruh/sessions/target.jsonl");
    let mut writer = store
        .create(
            &target,
            &bruh_core::session::Meta {
                provider: bruh_core::provider::ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: root.display().to_string(),
            },
        )
        .unwrap();
    writer
        .append(&bruh_core::Item::user("target question"))
        .unwrap();
    writer
        .append(&bruh_core::Item::assistant("target answer"))
        .unwrap();
    drop(writer);
    let revision = store.metadata(&target).unwrap().revision;
    store
        .rename(&target, revision, Some("target session"))
        .unwrap();
    pty.type_text("draft kept");
    pty.send(key::CTRL_S);
    pty.until_volatile(|vt| {
        vt.screen().contains("Resume session") && vt.screen().contains("target session")
    });
    pty.send(key::UP);
    pty.until_volatile(|vt| {
        vt.rows()
            .iter()
            .any(|row| row.contains('❯') && row.contains("target session"))
    });
    pty.send(key::ENTER);
    pty.until_volatile(|vt| {
        vt.typed() == "draft kept"
            && vt.status().contains("TOOLCLL")
            && vt
                .screen()
                .contains("opening target session at the next idle boundary")
    });
    pty.until(|vt| {
        vt.typed() == "draft kept"
            && vt.status().contains("target session")
            && vt.transcript().iter().any(|row| row == "target answer")
    });
    let old = store.load(&Session::resume_journal()).unwrap();
    assert!(old.items.contains(&bruh_core::Item::assistant(
        "old loop finished before switching"
    )));
    assert!(bruh_core::encode(&old.items).is_unchanged());
    assert_eq!(
        store.load(&target).unwrap().items,
        [
            bruh_core::Item::user("target question"),
            bruh_core::Item::assistant("target answer")
        ]
    );
    assert!(
        !pty.vt
            .transcript()
            .iter()
            .any(|row| row.contains("interrupted"))
    );
}

#[test]
fn quit_shortcuts_during_tools_repair_the_exchange_before_exiting() {
    for quit in [key::CTRL_C, key::CTRL_D] {
        let script =
            r#"{"steps":[{"calls":[{"id":"held","name":"sleep","args":"{\"ms\":10000}"}]}]}"#;
        let mut pty = Session::new(script)
            .session()
            .size(100, 20)
            .resume(vec![
                bruh_core::Item::user("old question"),
                bruh_core::Item::assistant("old answer"),
            ])
            .start();
        pty.type_text("go");
        pty.send(key::ENTER);
        pty.until_volatile(|vt| vt.status().contains("TOOLCLL"));
        pty.type_text("clear this draft first");
        pty.send(key::CTRL_C);
        pty.until_volatile(|vt| vt.typed().is_empty() && vt.status().contains("TOOLCLL"));
        pty.send(quit);
        pty.until(|vt| {
            !vt.rows().iter().any(|row| row.contains(''))
                && vt.transcript().join("").contains("--resume /")
        });
        use bruh_core::session_store::SessionStore;
        let root = Session::directory();
        let store = bruh_session_store::LocalStore::new(&root.join(".bruh")).unwrap();
        let loaded = store.load(&Session::resume_journal()).unwrap();
        assert!(bruh_core::encode(&loaded.items).is_unchanged());
        assert!(
            loaded
                .items
                .iter()
                .any(|item| matches!(item, bruh_core::Item::ToolResult { is_error: true, .. }))
        );
    }
}

#[test]
fn provider_retries_update_the_diagnostics_panel_without_entering_chat_or_the_journal() {
    let script = r#"{"steps":[
        {"delay_ms":500,"error":"transient retry marker","retryable":true},
        {"text":"recovered behind diagnostics"}
    ]}"#;
    let mut pty = Session::new(script)
        .session()
        .size(110, 22)
        .config("retry:\n  initial_backoff_ms: 10\n  max_backoff_ms: 10\n")
        .resume(vec![
            bruh_core::Item::user("old question"),
            bruh_core::Item::assistant("old answer"),
        ])
        .start();
    let journal = Session::resume_journal();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("PROVIDR"));
    pty.send(key::CTRL_W);
    pty.until_volatile(|vt| vt.screen().contains("Diagnostics"));
    pty.until(|vt| {
        vt.screen().contains("transient retry marker")
            && std::fs::read_to_string(&journal)
                .unwrap_or_default()
                .contains("recovered behind diagnostics")
    });
    let panel = pty.vt.screen();
    assert!(panel.contains("Diagnostics"), "{panel}");
    assert!(panel.contains("WARNING · provider"), "{panel}");
    assert!(!panel.contains("recovered behind diagnostics"), "{panel}");
    assert!(
        !std::fs::read_to_string(&journal)
            .unwrap()
            .contains("transient retry marker"),
        "retry diagnostic entered the session journal"
    );
    pty.send(key::CTRL_W);
    pty.until(|vt| {
        vt.status().contains("WAITING")
            && vt
                .transcript()
                .iter()
                .any(|row| row == "recovered behind diagnostics")
    });
    let transcript = pty.vt.transcript().join("\n");
    assert_eq!(
        transcript.matches("recovered behind diagnostics").count(),
        1
    );
    assert!(
        !transcript.contains("transient retry marker"),
        "{transcript}"
    );
    assert_eq!(pty.vt.diagnostics_badge().as_deref(), Some("i 1"));
    pty.send(key::CTRL_W);
    pty.until(|vt| {
        vt.screen().contains("Diagnostics") && vt.screen().contains("transient retry marker")
    });
}

#[test]
fn provider_errors_behind_a_panel_show_the_reason_above_the_failed_footer() {
    let script = r#"{"steps":[{"delay_ms":500,"text":"prose before provider failure",
        "calls":[{"id":"progress","name":"sleep","args":"{\"ms\":10}"}]}]}"#;
    let mut pty = Session::new(script)
        .session()
        .kitty()
        .size(110, 22)
        .resume(vec![
            bruh_core::Item::user("old question"),
            bruh_core::Item::assistant("old answer"),
        ])
        .start();
    let journal = Session::resume_journal();
    pty.type_text("go");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("PROVIDR"));
    pty.send(key::CTRL_M);
    pty.until_volatile(|vt| vt.screen().contains("Manage MCP servers"));
    pty.until_volatile(|vt| {
        vt.screen().contains("Manage MCP servers")
            && std::fs::read_to_string(&journal)
                .unwrap_or_default()
                .contains("slept 10ms")
    });
    pty.pump_for(Duration::from_millis(100));
    assert!(pty.vt.screen().contains("Manage MCP servers"));
    pty.send(key::ESC);
    pty.until(|vt| {
        vt.status().contains("WAITING")
            && vt
                .transcript()
                .iter()
                .any(|row| row == "prose before provider failure")
    });
    assert_eq!(pty.vt.diagnostics_badge().as_deref(), Some("! 1"));
    pty.send(key::CTRL_W);
    pty.until(|vt| {
        vt.screen().contains("Diagnostics")
            && vt.screen().contains("mock script ran out at round trip 2")
    });
    assert!(pty.vt.screen().contains("ERROR · root"));
    pty.send(key::ESC);
    pty.until(|vt| vt.prompt().is_some() && vt.status().contains("WAITING"));
    assert_eq!(pty.vt.diagnostics_badge().as_deref(), Some("i 1"));
    let clears = pty.vt.history_clears;
    pty.send(key::CTRL_L);
    pty.until(|vt| vt.history_clears > clears && vt.prompt().is_some());
    let transcript = pty.vt.transcript().join("\n");
    assert_eq!(
        transcript.matches("prose before provider failure").count(),
        1
    );
    assert_eq!(
        transcript
            .matches("mock script ran out at round trip 2")
            .count(),
        1
    );
    let reason = transcript
        .find("mock script ran out at round trip 2")
        .unwrap();
    let footer = transcript[reason..].find("failed").expect(&transcript);
    assert!(footer > 0, "{transcript}");
    pty.send(key::CTRL_W);
    pty.until(|vt| {
        vt.screen().contains("Diagnostics")
            && vt.screen().contains("mock script ran out at round trip 2")
    });
}

#[test]
fn computers_panel_shows_what_the_session_uses_and_toggles_local_without_losing_the_draft() {
    let mut pty = Session::new(&says("unused")).size(110, 24).kitty()
        .config("version: 1\ncomputer_providers:\n  laptop:\n    ssh:\n      host: laptop\n      user: alex\n")
        .start();
    pty.type_text("computer draft");
    pty.send(key::CTRL_H);
    // A whole frame, not one half repainted: the detail below the table is
    // drawn after the table.
    pty.until_volatile(|vt| {
        vt.sync_depth == 0 && vt.screen().contains("Computers") && vt.screen().contains("0 in use")
    });
    assert!(pty.vt.screen().contains("local"));
    assert!(pty.vt.screen().contains("Agents: root"));
    // A provider no agent attached is not in use.
    assert!(!pty.vt.screen().contains("laptop"));
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.screen().contains("INACTIVE"));
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.screen().contains("ACTIVE") && !vt.screen().contains("INACTIVE"));
    pty.send(key::CTRL_H);
    pty.until_volatile(|vt| vt.typed() == "computer draft" && vt.prompt().is_some());
    pty.send(key::CTRL_U);
    pty.type_text(":computers");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.screen().contains("Computers"));
    pty.send(key::ESC);
    pty.until_volatile(|vt| vt.prompt().is_some());
}

#[test]
fn a_retired_computers_section_is_ignored_at_startup_and_on_reload() {
    let initial = "version: 1\ncomputers:\n  first:\n    enabled: true\n    ssh: {host: offline.invalid, user: fixture}\n  broken: {docker: {}}\n";
    let mut pty = Session::new(&says("unused"))
        .size(110, 24)
        .kitty()
        .config(initial)
        .start();
    let config_path = Session::directory().join(".bruh/config.yaml");
    pty.type_text("retired draft");
    pty.send(key::CTRL_H);
    pty.until_volatile(|vt| vt.screen().contains("local") && vt.screen().contains("0 in use"));
    assert!(!pty.vt.screen().contains("first"));
    std::fs::write(
        &config_path,
        "version: 1\ncomputers:\n  second: {ssh: {host: offline.invalid, user: fixture}}\ncomputer_providers:\n  third:\n    ssh: {host: offline.invalid, user: fixture, cwd: /changed}\n",
    )
    .unwrap();
    pty.pump_for(Duration::from_millis(300));
    for name in ["second", "third"] {
        assert!(!pty.vt.screen().contains(name), "{name} is not in use");
    }
    pty.send(key::CTRL_H);
    pty.until_volatile(|vt| vt.typed() == "retired draft");
}

#[test]
fn goal_checks_continue_in_the_same_turn_without_showing_private_json() {
    let script = serde_json::json!({"window":200000,"steps":[
        {"delay_ms":700,"text":"candidate answer"},
        {"delay_ms":900,"text":r#"{"status":"continue","reason":"test not run","next_step":"run the test"}"#},
        {"text":"verified answer"},
        {"text":r#"{"status":"achieved","reason":"test passed","next_step":""}"#},
        {"text":"unrelated answer"}
    ]}).to_string();
    let mut pty = Session::new(&script).size(140, 20).start();
    assert!(!pty.vt.status().contains("goal"));
    pty.type_text(":goal pass the test");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("goal working"));
    assert!(!pty.vt.status().contains("pass the test"));
    pty.until_volatile(|vt| {
        vt.status().contains("CHECKNG") && vt.status().contains("goal checking")
    });
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row.contains("goal check: completed"))
            && vt.status().contains("WAITING")
            && vt.status().contains("goal completed")
    });
    let transcript = pty.vt.transcript().join("\n");
    assert!(!pty.vt.status().contains("pass the test"));
    assert_eq!(transcript.matches("goal check:").count(), 2, "{transcript}");
    pty.type_text("another question");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row.contains("unrelated answer"))
            && vt.status().contains("goal completed")
    });
    assert!(transcript.contains("candidate answer"), "{transcript}");
    assert!(transcript.contains("verified answer"), "{transcript}");
    assert!(transcript.contains("continuing (1/5)"), "{transcript}");
    assert!(
        !transcript.contains("next_step"),
        "private JSON leaked: {transcript}"
    );
    assert!(!transcript.contains("script ran out"), "{transcript}");
}

#[test]
fn clearing_goal_while_checking_cancels_the_check_without_another_model_call() {
    let script = serde_json::json!({"window":200000,"steps":[
        {"text":"candidate answer"},
        {"delay_ms":10000,"text":r#"{"status":"continue","reason":"missing","next_step":"more work"}"#}
    ]}).to_string();
    let mut pty = Session::new(&script).size(100, 20).start();
    pty.type_text(":goal pass the test");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("CHECKNG"));
    pty.type_text(":goal clear");
    pty.send(key::ENTER);
    pty.until(|vt| vt.status().contains("WAITING"));
    pty.type_text(":goal");
    pty.send(key::ENTER);
    pty.until(|vt| vt.screen().contains("No goal is set."));
    assert!(!pty.vt.status().contains("goal"));
    assert!(!pty.vt.transcript().join("\n").contains("goal check:"));
    assert!(!pty.vt.transcript().join("\n").contains("script ran out"));
}

#[test]
fn goal_blocked_and_failed_outcomes_are_visible_in_chat_and_status() {
    for (response, expected, message) in [
        (
            r#"{"status":"blocked","reason":"needs access","next_step":""}"#,
            "blocked",
            "needs access",
        ),
        ("not JSON", "failed", "checker failed"),
    ] {
        let script = serde_json::json!({"window":200000,"steps":[
            {"text":"I am done"}, {"text":response}
        ]})
        .to_string();
        let mut pty = Session::new(&script).size(110, 20).start();
        pty.type_text(":goal test the change");
        pty.send(key::ENTER);
        pty.until(|vt| {
            vt.status().contains(&format!("goal {expected}")) && vt.status().contains("WAITING")
        });
        let transcript = pty.vt.transcript().join("\n");
        assert!(transcript.contains("goal check:"), "{transcript}");
        assert!(transcript.contains(message), "{transcript}");
        assert!(!pty.vt.status().contains("completed"));
    }
}

#[test]
fn interrupting_a_goal_check_keeps_a_paused_badge_without_announcing_success() {
    let script = serde_json::json!({"window":200000,"steps":[
        {"text":"candidate answer"},
        {"delay_ms":10000,"text":r#"{"status":"achieved","reason":"done","next_step":""}"#}
    ]})
    .to_string();
    let mut pty = Session::new(&script).size(110, 20).start();
    pty.type_text(":goal test the change");
    pty.send(key::ENTER);
    pty.until_volatile(|vt| vt.status().contains("goal checking"));
    pty.send(key::ESC);
    pty.until(|vt| vt.status().contains("goal paused") && vt.status().contains("WAITING"));
    assert!(
        !pty.vt
            .transcript()
            .join("\n")
            .contains("goal check: completed")
    );
}

#[test]
fn goal_controls_update_during_provider_and_tool_work_without_queued_chat() {
    for tools in [false, true] {
        let steps = if tools {
            serde_json::json!([
                {"calls":[{"id":"held","name":"sleep","args":"{\"ms\":3000}"}]},
                {"delay_ms":3000,"text":"original work finished"}
            ])
        } else {
            serde_json::json!([{ "delay_ms":3000, "text":"original work finished" }])
        };
        let script = serde_json::json!({"window":200000,"steps":steps}).to_string();
        let mut pty = Session::new(&script).size(120, 24).start();
        pty.type_text("original request");
        pty.send(key::ENTER);
        let phase = if tools { "TOOLCLL" } else { "PROVIDR" };
        pty.until_volatile(|vt| vt.status().contains(phase));
        pty.type_text(":goal first criterion");
        pty.send(key::ENTER);
        pty.until_volatile(|vt| {
            vt.status().contains("goal working") && vt.status().contains(phase)
        });
        assert!(!pty.vt.transcript().join("\n").contains("input_pending"));
        assert!(!pty.vt.screen().contains("Work toward this goal"));
        assert!(!pty.vt.screen().contains("⇢"));
        pty.type_text(":goal replacement");
        pty.send(key::ENTER);
        pty.type_text(":goal clear");
        pty.send(key::ENTER);
        pty.until_volatile(|vt| {
            !vt.status().contains("goal working") && vt.status().contains(phase)
        });
        pty.until(|vt| {
            vt.status().contains("WAITING")
                && vt
                    .transcript()
                    .iter()
                    .any(|row| row.contains("original work finished"))
        });
        let transcript = pty.vt.transcript().join("\n");
        assert_eq!(transcript.matches("YOU ·").count(), 1, "{transcript}");
        assert!(
            !transcript.contains("Work toward this goal"),
            "{transcript}"
        );
        assert!(!transcript.contains("⇢"), "{transcript}");
        assert!(!transcript.contains("goal check:"), "{transcript}");
        assert!(!transcript.contains("input_pending"), "{transcript}");
        assert!(!transcript.contains("script ran out"), "{transcript}");
        if tools {
            assert!(transcript.contains("slept 3000ms"), "{transcript}");
        }
    }
}

/// A journal another process holds open cannot be resumed here. Saying nothing
/// leaves the user looking at the old (often empty) conversation, wondering.
#[test]
fn ctrl_s_says_why_a_session_open_elsewhere_cannot_be_resumed() {
    let mut owner = Session::new(&says("noted")).size(80, 12).session().start();
    owner.type_text("hello");
    owner.send(key::ENTER);
    owner.until(|vt| vt.rows().iter().any(|r| r == "noted") && vt.prompt().is_some());

    let mut pty = Session::new(&says("current session still usable"))
        .size(120, 16)
        .session()
        .start();
    pty.type_text("draft kept");
    pty.send(key::CTRL_S);
    pty.until_volatile(|vt| {
        vt.screen().contains("Resume session") && vt.rows().iter().any(|row| row.contains('❯'))
    });
    pty.send(key::ENTER);
    pty.until(|vt| {
        live_frame(vt)
            && vt.typed() == "draft kept"
            && vt.rows().iter().any(|row| {
                row.starts_with("switch to ")
                    && row.contains("failed:")
                    && row.contains("open in another bruh process")
            })
    });
    assert!(
        !pty.vt.transcript().iter().any(|row| row == "noted"),
        "switched anyway: {:#?}",
        pty.vt.rows()
    );
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.status().contains("WAITING")
            && vt
                .transcript()
                .iter()
                .any(|row| row == "current session still usable")
    });
    drop(owner);
}

/// Over a slow link, SSH from a phone through GNU screen, resending the whole
/// ledger takes minutes, and the phone's keyboard changes the height every
/// time it opens. Height changes refit in place; width changes and resumes
/// write only the newest entries; Ctrl-L still writes all of them.
#[test]
fn height_changes_keep_scrollback_and_rebuilds_write_only_the_newest_entries() {
    let items = (0..80)
        .map(|i| bruh_core::Item::assistant(format!("checkpoint-{i:03}")))
        .collect();
    let mut pty = Session::new(&says("unused"))
        .config("tui:\n  scrollback-items: 30\n")
        .size(80, 24)
        .resume(items)
        .start();
    let count =
        |vt: &harness::vt::Vt, needle: &str| vt.transcript().join("\n").matches(needle).count();
    let newest_only = |vt: &harness::vt::Vt| {
        (0..50).all(|i| count(vt, &format!("checkpoint-{i:03}")) == 0)
            && (50..80).all(|i| count(vt, &format!("checkpoint-{i:03}")) == 1)
            && count(vt, "earlier items not shown · Ctrl-L shows all") == 1
            && count(vt, "WAITING") == 1
    };
    assert!(newest_only(&pty.vt), "{}", numbered(&pty.vt.transcript()));
    assert_eq!(count(&pty.vt, "50 earlier items not shown"), 1);

    let clears = pty.vt.history_clears;
    for height in [14, 24, 10, 24] {
        let reports = pty.vt.cursor_reports;
        pty.resize(80, height);
        pty.until(|vt| vt.cursor_reports > reports && vt.status().contains("WAITING"));
        assert_eq!(
            pty.vt.history_clears, clears,
            "a height change rewrote scrollback"
        );
        assert!(newest_only(&pty.vt), "{}", numbered(&pty.vt.transcript()));
    }

    pty.resize(100, 24);
    pty.until(|vt| vt.history_clears > clears && vt.status().contains("WAITING"));
    assert!(newest_only(&pty.vt), "{}", numbered(&pty.vt.transcript()));

    let clears = pty.vt.history_clears;
    pty.send(key::CTRL_L);
    pty.until(|vt| vt.history_clears > clears && vt.status().contains("WAITING"));
    let all = pty.vt.transcript().join("\n");
    for i in 0..80 {
        assert_eq!(
            all.matches(&format!("checkpoint-{i:03}")).count(),
            1,
            "{all}"
        );
    }
    assert!(!all.contains("earlier items not shown"), "{all}");

    let clears = pty.vt.history_clears;
    pty.resize(90, 24);
    pty.until(|vt| vt.history_clears > clears && vt.status().contains("WAITING"));
    assert!(newest_only(&pty.vt), "{}", numbered(&pty.vt.transcript()));
}

/// A journal outside the session directory, `--resume`d or named by
/// `--session`, is the host's to open (RFC 0037): continued, created where
/// it says, or written as a copy that leaves the original alone.
#[test]
fn journals_outside_the_session_directory_open_on_the_embedded_host() {
    use bruh_core::session_store::SessionStore;
    let dir = Session::directory();
    let _ = std::fs::remove_dir_all(&dir);
    let elsewhere = dir.join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let store = bruh_session_store::LocalStore::new(&dir.join(".bruh")).unwrap();
    let old = elsewhere.join("old.jsonl");
    let meta = bruh_core::session::Meta {
        provider: bruh_core::provider::ProviderId::default_instance("mock"),
        model: "mock-1".into(),
        cwd: dir.display().to_string(),
    };
    let mut writer = store.create(&old, &meta).unwrap();
    writer
        .append(&bruh_core::Item::user("old question"))
        .unwrap();
    writer
        .append(&bruh_core::Item::assistant("old answer"))
        .unwrap();
    drop(writer);
    let ask = |pty: &mut harness::Pty, question: &str, answer: &str| {
        pty.type_text(question);
        pty.send(key::ENTER);
        pty.until(|vt| vt.transcript().iter().any(|row| row == answer) && vt.prompt().is_some());
        pty.send(key::CTRL_D);
        pty.wait_for_exit(Duration::from_secs(60));
    };
    let texts = |path: &std::path::Path| -> Vec<String> {
        store
            .load(path)
            .unwrap()
            .items
            .iter()
            .filter_map(|item| match item {
                bruh_core::Item::Message { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    };

    // Continued where it is.
    let mut pty = Session::new(&says("continued answer"))
        .session()
        .resume_path(old.clone())
        .start();
    pty.until(|vt| vt.transcript().iter().any(|row| row == "old answer"));
    ask(&mut pty, "continue here", "continued answer");
    assert_eq!(
        texts(&old),
        [
            "old question",
            "old answer",
            "continue here",
            "continued answer"
        ]
    );

    // A new journal where `--session` says.
    let fresh = elsewhere.join("fresh.jsonl");
    let mut pty = Session::new(&says("fresh answer"))
        .journal(fresh.clone())
        .start();
    ask(&mut pty, "fresh question", "fresh answer");
    assert_eq!(texts(&fresh), ["fresh question", "fresh answer"]);

    // A copy: the original is only read.
    let copy = elsewhere.join("copy.jsonl");
    let mut pty = Session::new(&says("copied answer"))
        .resume_path(old.clone())
        .journal(copy.clone())
        .start();
    pty.until(|vt| vt.transcript().iter().any(|row| row == "continued answer"));
    ask(&mut pty, "in the copy", "copied answer");
    assert_eq!(
        texts(&copy),
        [
            "old question",
            "old answer",
            "continue here",
            "continued answer",
            "in the copy",
            "copied answer"
        ]
    );
    assert_eq!(texts(&old).len(), 4, "the original changed");
}
