use super::*;
use unicode_width::UnicodeWidthStr;

#[test]
fn agent_notes_and_replies_keep_word_spacing_and_quiet_chrome_on_the_terminal() {
    let note = "Actual Node 22.16: safe **SMOKE** PASS. Use `npm start` with explicit flags.\n\nActualNode22.16 safeSMOKE alreadyPASS is literal source text.";
    let script = serde_json::json!({"steps": [
        {"calls": [{"id": "create", "name": "script", "args": serde_json::json!({"source":"agents.spawn({name:'helper', task:'report readable progress'});"}).to_string()}]},
        {"text": "Root parked."},
        {"text": "Progress observed."},
        {"text": "All updates handled."},
        {"agent": "helper", "delay_ms": 400, "calls": [{"id": "note", "name": "script", "args": serde_json::json!({"source": format!("return await agents.send('root', {});", serde_json::to_string(note).unwrap())}).to_string()}]},
        {"agent": "helper", "delay_ms": 800, "text": "Verified **reply** with normal word spacing."}
    ]}).to_string();
    let mut pty = Session::new(&script).size(160, 60).start();
    pty.type_text("delegate");
    pty.send(key::ENTER);
    pty.until(|vt| {
        vt.transcript()
            .iter()
            .any(|row| row.contains("All updates handled."))
    });
    pty.settle();
    let transcript = pty.vt.transcript().join("\n");
    println!("--- styled subagent updates ---\n{transcript}");
    assert_eq!(
        transcript.matches("helper · NOTE").count(),
        1,
        "{transcript}"
    );
    assert_eq!(
        transcript.matches("helper · REPLY").count(),
        1,
        "{transcript}"
    );
    for text in [
        "  │ Actual Node 22.16: safe SMOKE PASS. Use npm start with explicit flags.",
        "  │ ActualNode22.16 safeSMOKE alreadyPASS is literal source text.",
        "  │ Verified reply with normal word spacing.",
    ] {
        assert_eq!(
            transcript.matches(text).count(),
            1,
            "missing or duplicated {text}: {transcript}"
        );
    }
    assert!(!transcript.contains("**SMOKE**"), "{transcript}");
    let rows = pty.vt.rows();
    let heading = rows
        .iter()
        .position(|row| row.contains("helper · NOTE"))
        .unwrap();
    let column = |row: usize, needle: &str| rows[row][..rows[row].find(needle).unwrap()].width();
    let sender = column(heading, "helper");
    let kind = column(heading, "NOTE");
    assert!(pty.vt.bold_at(sender, heading));
    assert!(!pty.vt.dim_at(sender, heading));
    assert!(pty.vt.dim_at(kind, heading));
    let body = rows
        .iter()
        .position(|row| row.contains("Actual Node 22.16:"))
        .unwrap();
    let border = column(body, "│");
    assert!(pty.vt.dim_at(border, body));
    let prose = column(body, "Actual Node");
    assert!(!pty.vt.dim_at(prose, body));
    let bold = column(body, "SMOKE");
    assert!(pty.vt.bold_at(bold, body));
    for width in [48, 160] {
        pty.resize(width, 60);
        pty.until_volatile(|vt| vt.size() == (width as usize, 60) && vt.prompt().is_some());
        pty.settle();
        let rebuilt = pty.vt.transcript().join("\n");
        assert_eq!(rebuilt.matches("helper · NOTE").count(), 1, "{rebuilt}");
        assert_eq!(rebuilt.matches("helper · REPLY").count(), 1, "{rebuilt}");
        assert_eq!(
            rebuilt.matches("Actual Node 22.16:").count(),
            1,
            "{rebuilt}"
        );
        assert_eq!(
            rebuilt
                .matches("ActualNode22.16 safeSMOKE alreadyPASS")
                .count(),
            1,
            "{rebuilt}"
        );
    }
}
