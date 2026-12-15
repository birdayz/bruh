use super::*;

struct HeldResources {
    _owner: Resources,
}

impl SessionResources for HeldResources {
    fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let _owner = self;
            std::future::pending::<()>().await;
        })
    }
}

fn held_resources(closed: &Arc<AtomicUsize>) -> Box<dyn SessionResources> {
    Box::new(HeldResources {
        _owner: Resources(closed.clone()),
    })
}

fn unhosted(closed: &Arc<AtomicUsize>) -> HostedSession {
    let (requests, _) = mpsc::unbounded_channel();
    let provider = Arc::new(Held {
        source: Arc::new(Semaphore::new(0)),
        branch: Arc::new(Semaphore::new(0)),
        requests,
    });
    HostedSession {
        agent: Agent::new(
            provider,
            bruh_core::Registry::new(),
            bruh_core::ToolCtx {
                cwd: std::env::temp_dir(),
            },
        ),
        // An intentionally missing provider makes Ui initialization fail.
        options: crate::tests::ui(false).opts,
        resources: held_resources(closed),
    }
}

#[tokio::test]
async fn local_terminal_eof_and_error_suspend_selected_and_background_roots() {
    for error in [false, true] {
        let mut ui = crate::tests::ui(false);
        let (root, selected) = bruh_core::driver::Root::elsewhere();
        let selected_suspended = root.suspender();
        ui.root = Some(root);
        ui.running_turn = Some(17);
        let mut background = crate::tests::ui(false);
        let (root, other) = bruh_core::driver::Root::elsewhere();
        let other_suspended = root.suspender();
        background.root = Some(root);
        background.running_turn = Some(23);
        let mut host = Host::default();
        host.views.push(background);
        ui.live = Some(Box::new(host));
        let (mut keys, keyboard) = Keys::scripted();
        if error {
            keyboard
                .send(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "terminal closed",
                )))
                .unwrap();
        }
        drop(keyboard);
        let mut screen = crate::tests::Recorder::new(100);
        tokio::time::timeout(
            Duration::from_secs(2),
            ui.interact(&mut screen, &mut keys, RootLocation::Local),
        )
        .await
        .unwrap()
        .unwrap();
        // The human did not ask to stop: the turns are suspended for the next
        // executor, not stopped (RFC 0035).
        assert_eq!(*selected.stop.borrow(), 0);
        assert_eq!(*other.stop.borrow(), 0);
        assert!(selected_suspended.load(Ordering::SeqCst));
        assert!(other_suspended.load(Ordering::SeqCst));
        assert!(ui.final_session().suspended);
        ui.shutdown_live().await;
        assert!(selected.dropped.has_changed().is_err());
        assert!(other.dropped.has_changed().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn sixteen_ignored_driver_and_resource_closes_share_bounded_graces() {
    let closed = Arc::new(AtomicUsize::new(0));
    let drivers_closed = Arc::new(AtomicUsize::new(0));
    let mut ui = crate::tests::ui(false);
    let mut host = Host::default();
    for _ in 0..16 {
        let guard = Resources(drivers_closed.clone());
        let driver = tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<Agent>().await
        });
        host.runners.insert(
            host.runners.len() as u64 + 1,
            Runner {
                driver: Some(driver),
                resources: Some(held_resources(&closed)),
                tasks: bruh_core::task::Tasks::new(),
                agents: None,
            },
        );
    }
    ui.live = Some(Box::new(host));
    let started = tokio::time::Instant::now();
    ui.shutdown_live().await;
    tokio::task::yield_now().await;
    assert_eq!(closed.load(Ordering::SeqCst), 16);
    assert_eq!(drivers_closed.load(Ordering::SeqCst), 16);
    assert!(started.elapsed() <= bruh_core::process::GRACE * 3);
}

#[tokio::test(start_paused = true)]
async fn failed_view_and_completed_unadopted_fork_cannot_hold_quit_open() {
    let closed = Arc::new(AtomicUsize::new(0));
    let mut ui = crate::tests::ui(false);
    let started = tokio::time::Instant::now();
    ui.adopt(unhosted(&closed), 80).await.unwrap();
    assert!(ui.message.as_deref().unwrap().contains("fork view failed"));
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    assert!(started.elapsed() <= bruh_core::process::GRACE * 2);

    let session = unhosted(&closed);
    let pending = tokio::spawn(async { Ok(session) });
    tokio::task::yield_now().await;
    assert!(pending.is_finished());
    let mut host = Host::default();
    host.pending = Some(pending);
    ui.live = Some(Box::new(host));
    let started = tokio::time::Instant::now();
    ui.shutdown_live().await;
    assert_eq!(closed.load(Ordering::SeqCst), 2);
    assert!(started.elapsed() <= bruh_core::process::GRACE * 2);
}

#[tokio::test(start_paused = true)]
async fn cancelling_host_shutdown_still_aborts_the_retained_driver_handle() {
    let closed = Arc::new(AtomicUsize::new(0));
    let guard = Resources(closed.clone());
    let runner = Runner {
        driver: Some(tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<Agent>().await
        })),
        resources: None,
        tasks: bruh_core::task::Tasks::new(),
        agents: None,
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(1), runner.shutdown())
            .await
            .is_err()
    );
    tokio::task::yield_now().await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}
