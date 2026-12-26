use super::*;

#[tokio::test]
async fn a_new_picker_choice_disarms_fork_open_before_the_generation_changes() {
    let mut ui = ui(false);
    let generation = ui.inbox.generation();
    ui.pending_fork = Some(tokio::spawn(async {
        Ok(Box::new(|| Ok(true)) as link::ForkOpening)
    }));
    ui.select_session(generation, "/other.jsonl".into());
    assert_eq!(
        ui.inbox.generation(),
        generation,
        "the choice has only been queued"
    );
    assert_eq!(ui.inbox.snapshot().actions.len(), 1);
    assert!(ui.pending_fork.is_none());
}

#[tokio::test]
async fn attached_terminal_eof_and_error_detach_without_stopping_before_root_drop() {
    for error in [false, true] {
        for panel in [false, true] {
            let mut ui = ui(false);
            let (root, remote) = link::Root::elsewhere();
            ui.root = Some(root);
            ui.running_turn = Some(17);
            ui.input.insert_str("unsent draft");
            let (mut keys, keyboard) = Keys::scripted();
            if error {
                keyboard
                    .send(Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "terminal closed",
                    )))
                    .unwrap();
            }
            // A real reader exits after sending an error, closing this channel.
            // No SIGHUP is delivered: EOF/error must itself be safe to handle.
            drop(keyboard);
            if panel {
                assert!(matches!(
                    ui.panel_wake(&mut keys, 100).await.unwrap(),
                    PanelWake::Terminal(Some(Err(_)) | None)
                ));
            }
            let mut screen = Recorder::new(100);
            tokio::time::timeout(
                Duration::from_secs(2),
                ui.interact(&mut screen, &mut keys, RootLocation::Attached),
            )
            .await
            .unwrap()
            .unwrap();
            // Hold Root through the asynchronous finish phase, just as terminal()
            // does. A premature stop is observable even before detachment can
            // race the adapter pump's stop receiver.
            assert!(!remote.dropped.has_changed().unwrap());
            assert_eq!(*remote.stop.borrow(), 0);
            assert_eq!(*remote.maintenance.borrow(), 0);
            assert_eq!(ui.running_turn, Some(17));
            assert_eq!(ui.input.text(), "unsent draft");
            ui.finish(&mut screen, &mut keys).await.unwrap();
            assert!(!remote.dropped.has_changed().unwrap());
            assert_eq!(*remote.stop.borrow(), 0);
            assert_eq!(*remote.maintenance.borrow(), 0);
            ui.root.take();
            assert!(remote.dropped.has_changed().is_err());
            assert_eq!(*remote.stop.borrow(), 0);
        }
    }
}

#[tokio::test]
async fn explicit_quit_stops_the_numbered_turn_and_waits_for_its_end_in_both_modes() {
    for location in [RootLocation::Embedded, RootLocation::Attached] {
        let mut ui = ui(false);
        let (root, mut remote) = link::Root::elsewhere();
        ui.root = Some(root);
        ui.running_turn = Some(27);
        let (mut keys, keyboard) = Keys::scripted();
        keyboard
            .send(Ok(TermEvent::Key(KeyEvent::new(
                KeyCode::Char('d'),
                KeyModifiers::CONTROL,
            ))))
            .unwrap();
        // Keep the reader open: only explicit Quit plus Ended can return.
        let owner = async {
            remote.stop.changed().await.unwrap();
            assert_eq!(*remote.stop.borrow(), 27);
            assert!(!remote.dropped.has_changed().unwrap());
            remote
                .news
                .send(ended_news(None, None, Phase::Idle, Default::default()))
                .unwrap();
        };
        let mut screen = Recorder::new(100);
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(ui.interact(&mut screen, &mut keys, location), owner)
        })
        .await
        .unwrap();
        result.unwrap();
        assert!(ui.quit_requested);
        assert!(ui.running_turn.is_none());
        assert_eq!(*remote.stop.borrow(), 27);
        assert!(!remote.dropped.has_changed().unwrap());
        ui.root.take();
        assert!(remote.dropped.has_changed().is_err());
    }
}
