use super::*;

/// The host names the session in the background between turns: idle
/// maintenance, which Escape cancels like a turn, without being one.
#[tokio::test]
async fn escape_cancels_real_idle_name_maintenance_without_consuming_the_draft_or_creating_a_turn()
{
    let mut ui = ui(false);
    ui.emit_history(
        100,
        &entries(&[
            Item::user("finished task"),
            Item::assistant("Existing answer."),
        ]),
        1,
        None,
    );
    ui.input.insert_str("keep this unsent draft");
    let before = ui.transcript.render(100);
    let (root, mut remote) = scripted();
    ui.root = Some(root);
    let (mut keys, keyboard) = Keys::scripted();
    let mut screen = Recorder::new(100);
    let human = async move {
        keyboard
            .send(Ok(TermEvent::Key(KeyEvent::from(KeyCode::Esc))))
            .unwrap();
        remote.remote.maintenance.changed().await.unwrap();
        // EOF exits without clearing the draft, so the postcondition can
        // distinguish Escape cancelling maintenance from editor mutation.
        drop(keyboard);
        remote
    };
    let (result, remote) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            ui.interact(&mut screen, &mut keys, RootLocation::Embedded),
            human
        )
    })
    .await
    .expect("idle Escape did not cancel naming");
    result.unwrap();
    assert_eq!(*remote.remote.maintenance.borrow(), 1);
    assert_eq!(*remote.remote.stop.borrow(), 0, "no turn to stop");
    assert_eq!(ui.input.text(), "keep this unsent draft");
    assert!(ui.running_turn.is_none());
    assert!(ui.turn_started.is_none());
    assert_eq!(ui.transcript.render(100), before);
    ui.shutdown_live().await;
}
