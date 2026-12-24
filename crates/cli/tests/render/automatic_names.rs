//! Naming must run in the shipped root wiring without consuming chat steps or
//! replacing explicit choices, including an explicit unnamed session.
use crate::harness::{Session, key};
use bruh_core::session_store::{AutoNameState, SessionQuery, SessionStore};

fn command(pty: &mut crate::harness::Pty, text: &str) {
    pty.type_text(text);
    pty.send(key::ENTER);
}

fn state(store: &bruh_session_store::LocalStore) -> Option<AutoNameState> {
    let session = store
        .list(&SessionQuery::default())
        .unwrap()
        .sessions
        .into_iter()
        .next()?;
    store.automatic_name_state(&session.path).unwrap()
}

fn attempts(store: &bruh_session_store::LocalStore) -> usize {
    let session = store
        .list(&SessionQuery::default())
        .unwrap()
        .sessions
        .into_iter()
        .next()
        .unwrap();
    store
        .load(&session.path)
        .unwrap()
        .auxiliary
        .iter()
        .filter(|call| call.purpose == "session_name")
        .count()
}

#[test]
fn automatic_names_defer_refine_and_respect_manual_names_and_clears() {
    let steps: Vec<_> = (1..=11)
        .map(|turn| serde_json::json!({"text": format!("answer-token-{turn:02}")}))
        .collect();
    let script = serde_json::json!({
        "window": 200000,
        "auto_names": [null, "Automatic session naming", "Adaptive session titles", "MUST NOT OVERWRITE"],
        "steps": steps
    }).to_string();
    let mut pty = Session::new(&script)
        .size(135, 26)
        .session()
        .no_context()
        .start();
    let store = bruh_session_store::LocalStore::new(&Session::directory().join(".bruh")).unwrap();
    command(&mut pty, "hello");
    pty.until_volatile(|vt| {
        vt.transcript().join("\n").contains("answer-token-01")
            && state(&store).is_some_and(|state| {
                state.attempted_through_human_turn == 1 && state.name.is_none()
            })
            && attempts(&store) == 1
    });
    command(&mut pty, "Implement automatic session naming");
    pty.until_volatile(|vt| vt.status().contains("Automatic session naming"));
    assert!(
        pty.written()
            .contains("\x1b]2;Automatic session naming - bruh")
    );
    for turn in 3..=4 {
        command(&mut pty, &format!("Continue title design step {turn}"));
        pty.until_volatile(|vt| {
            vt.transcript()
                .join("\n")
                .contains(&format!("answer-token-{turn:02}"))
                && vt.prompt().is_some()
                && vt.status().contains("WAITING")
        });
        assert_eq!(state(&store).unwrap().attempted_through_human_turn, 2);
    }
    command(&mut pty, "Refine names when the conversation changes focus");
    pty.until_volatile(|vt| vt.status().contains("Adaptive session titles"));
    assert_eq!(state(&store).unwrap().attempted_through_human_turn, 5);
    assert!(!pty.vt.transcript().join("\n").contains("\"name\""));
    command(&mut pty, ":name My pinned session");
    pty.until_volatile(|vt| vt.status().contains("My pinned session"));
    for turn in 6..=8 {
        command(&mut pty, &format!("Another topic step {turn}"));
        pty.until_volatile(|vt| {
            vt.transcript()
                .join("\n")
                .contains(&format!("answer-token-{turn:02}"))
                && vt.prompt().is_some()
                && vt.status().contains("WAITING")
        });
    }
    assert!(
        state(&store).is_none(),
        "manual name did not pin the session"
    );
    // The wait above may have matched while a frame was still arriving (a
    // macOS pty read often ends mid-frame); judge the status once it lands.
    pty.settle();
    assert!(
        pty.vt.status().contains("My pinned session"),
        "{}",
        pty.vt.status()
    );
    command(&mut pty, ":name -");
    pty.until_volatile(|vt| vt.screen().contains("session name cleared"));
    for turn in 9..=11 {
        command(&mut pty, &format!("A later topic step {turn}"));
        pty.until_volatile(|vt| {
            vt.transcript()
                .join("\n")
                .contains(&format!("answer-token-{turn:02}"))
                && vt.prompt().is_some()
                && vt.status().contains("WAITING")
        });
    }
    let saved = store
        .list(&SessionQuery::default())
        .unwrap()
        .sessions
        .remove(0);
    assert!(saved.name.is_none());
    assert!(
        state(&store).is_none(),
        "manual clear re-enabled automatic naming"
    );
    let loaded = store.load(&saved.path).unwrap();
    assert_eq!(
        loaded
            .auxiliary
            .iter()
            .filter(|call| call.purpose == "session_name")
            .count(),
        3
    );
    assert!(!pty.vt.status().contains("MUST NOT OVERWRITE"));
    command(&mut pty, ":quit");
    assert!(
        pty.wait_for_exit(std::time::Duration::from_secs(15))
            .success()
    );
}
