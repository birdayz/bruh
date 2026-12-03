use super::*;
use crate::{ConfigHub, MemoryLoader};
use std::sync::Mutex;
use tokio::sync::Notify;

#[derive(Clone, PartialEq, Eq)]
struct Config {
    engine: u32,
    other: u32,
}
fn config(engine: u32) -> Config {
    Config { engine, other: 0 }
}

#[derive(Clone)]
struct Fixture {
    built: Arc<Mutex<Vec<u32>>>,
    cleaned: Arc<Mutex<Vec<u32>>>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    retirement: Retirement,
    stall: bool,
}
impl Fixture {
    fn new(retirement: Retirement) -> Self {
        Self {
            built: Arc::default(),
            cleaned: Arc::default(),
            entered: Arc::default(),
            release: Arc::default(),
            retirement,
            stall: false,
        }
    }
}
#[async_trait]
impl Factory<u32> for Fixture {
    type Component = u32;
    async fn build(&self, value: u32) -> Result<u32> {
        self.built.lock().unwrap().push(value);
        if value == 2 && self.stall {
            self.entered.notify_one();
            self.release.notified().await;
        }
        assert!(value != 17, "fixture panic");
        ensure!(value != 13, "fixture rejected");
        Ok(value)
    }
    fn retirement(&self) -> Retirement {
        self.retirement
    }
    async fn retire(&self, value: &u32) -> Result<()> {
        self.cleaned.lock().unwrap().push(*value);
        assert!(*value != 23, "fixture cleanup panic");
        ensure!(*value != 19, "fixture cleanup failure");
        Ok(())
    }
}
async fn until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while !ready() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn owners_are_exhaustive_unique_and_sealed() {
    let hub = ConfigHub::start(MemoryLoader::new(config(1)))
        .await
        .unwrap();
    let mut runtime = Runtime::new(config(1), ["engine", "other"]);
    runtime
        .register("engine", |c| c.engine, Values(Ok::<_, anyhow::Error>))
        .await
        .unwrap();
    assert!(
        runtime
            .attach(hub.handle())
            .unwrap_err()
            .to_string()
            .contains("unowned")
    );
    assert!(
        runtime
            .register("engine", |c| c.engine, Values(Ok::<_, anyhow::Error>))
            .await
            .is_err()
    );
    runtime
        .restart_required("other", |c| c.other, "fixture startup setting")
        .unwrap();
    runtime.attach(hub.handle()).unwrap();
    assert!(
        runtime
            .restart_required("other", |c| c.other, "late")
            .unwrap_err()
            .to_string()
            .contains("sealed")
    );
    runtime.settle(&hub.handle()).await.unwrap();
    runtime.close().await;
    hub.close().await;
}

#[tokio::test]
async fn factory_is_shared_by_startup_and_reload_and_unrelated_edits_do_not_rebuild() {
    let fixture = Fixture::new(Retirement::Drain);
    let loader = MemoryLoader::new(config(1));
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let mut runtime = Runtime::new(config(1), ["engine"]);
    let engine = runtime
        .register("engine", |c| c.engine, fixture.clone())
        .await
        .unwrap();
    runtime.attach(hub.handle()).unwrap();
    let old = engine.pin().unwrap();
    loader.publish(Config {
        engine: 1,
        other: 9,
    });
    hub.handle().settle().await.unwrap();
    runtime.settle(&hub.handle()).await.unwrap();
    assert_eq!(*fixture.built.lock().unwrap(), [1]);
    loader.publish(config(3));
    hub.handle().settle().await.unwrap();
    runtime.settle(&hub.handle()).await.unwrap();
    assert_eq!(*engine.pin().unwrap(), 3);
    assert_eq!(*old, 1);
    assert!(fixture.cleaned.lock().unwrap().is_empty());
    drop(old);
    until(|| fixture.cleaned.lock().unwrap().contains(&1)).await;
    runtime.close().await;
    assert!(engine.pin().is_err());
    assert_eq!(*fixture.cleaned.lock().unwrap(), [1, 3]);
    hub.close().await;
}

#[tokio::test]
async fn failed_build_keeps_active_generation_and_reverting_does_not_reconstruct_it() {
    let fixture = Fixture::new(Retirement::Drain);
    let loader = MemoryLoader::new(config(1));
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let mut runtime = Runtime::new(config(1), ["engine"]);
    let mut diagnostics = runtime.diagnostics();
    let engine = runtime
        .register("engine", |c| c.engine, fixture.clone())
        .await
        .unwrap();
    runtime.attach(hub.handle()).unwrap();
    loader.publish(config(13));
    hub.handle().settle().await.unwrap();
    assert!(runtime.settle(&hub.handle()).await.is_err());
    assert_eq!(*engine.pin().unwrap(), 1);
    assert!(
        diagnostics
            .recv()
            .await
            .unwrap()
            .message
            .contains("fixture rejected")
    );
    loader.publish(Config {
        engine: 13,
        other: 1,
    });
    hub.handle().settle().await.unwrap();
    assert!(runtime.settle(&hub.handle()).await.is_err());
    loader.publish(config(1));
    hub.handle().settle().await.unwrap();
    runtime.settle(&hub.handle()).await.unwrap();
    assert_eq!(*fixture.built.lock().unwrap(), [1, 13]);
    assert!(fixture.cleaned.lock().unwrap().is_empty());
    runtime.close().await;
    hub.close().await;
}

#[tokio::test]
async fn superseded_construction_is_disposed_without_publication() {
    let mut fixture = Fixture::new(Retirement::Drain);
    fixture.stall = true;
    let loader = MemoryLoader::new(config(1));
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let mut runtime = Runtime::new(config(1), ["engine"]);
    let engine = runtime
        .register("engine", |c| c.engine, fixture.clone())
        .await
        .unwrap();
    runtime.attach(hub.handle()).unwrap();
    loader.publish(config(2));
    fixture.entered.notified().await;
    loader.publish(config(3));
    hub.handle().settle().await.unwrap();
    assert_eq!(*engine.pin().unwrap(), 1);
    fixture.release.notify_one();
    runtime.settle(&hub.handle()).await.unwrap();
    assert_eq!(*engine.pin().unwrap(), 3);
    until(|| fixture.cleaned.lock().unwrap().contains(&2)).await;
    assert_eq!(*fixture.built.lock().unwrap(), [1, 2, 3]);
    runtime.close().await;
    hub.close().await;
}

#[tokio::test]
async fn revocation_cleans_up_without_waiting_for_old_leases() {
    let fixture = Fixture::new(Retirement::Revoke);
    let loader = MemoryLoader::new(config(1));
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let mut runtime = Runtime::new(config(1), ["engine"]);
    let engine = runtime
        .register("engine", |c| c.engine, fixture.clone())
        .await
        .unwrap();
    runtime.attach(hub.handle()).unwrap();
    let old = engine.pin().unwrap();
    loader.publish(config(3));
    hub.handle().settle().await.unwrap();
    runtime.settle(&hub.handle()).await.unwrap();
    until(|| fixture.cleaned.lock().unwrap().contains(&1)).await;
    assert_eq!(*old, 1);
    runtime.close().await;
    assert!(fixture.cleaned.lock().unwrap().contains(&3));
    drop(old);
    hub.close().await;
}

#[tokio::test]
async fn delegated_invalid_overlay_keeps_its_last_good_value() {
    let loader = MemoryLoader::new(config(1));
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let mut runtime = Runtime::new(config(1), ["engine"]);
    let section = runtime
        .try_reconciled(
            "engine",
            |c| {
                ensure!(c.engine != 13, "overlay collision");
                Ok(c.engine)
            },
            Retirement::Revoke,
        )
        .unwrap();
    runtime.attach(hub.handle()).unwrap();
    loader.publish(config(13));
    hub.handle().settle().await.unwrap();
    assert!(runtime.settle(&hub.handle()).await.is_err());
    assert_eq!(*section.current().value, 1);
    loader.publish(config(3));
    hub.handle().settle().await.unwrap();
    runtime.settle(&hub.handle()).await.unwrap();
    assert_eq!(*section.current().value, 3);
    runtime.close().await;
    hub.close().await;
}

#[tokio::test]
async fn restart_only_settings_report_instead_of_claiming_live_application() {
    let loader = MemoryLoader::new(config(1));
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let mut runtime = Runtime::new(config(1), ["engine"]);
    let mut diagnostics = runtime.diagnostics();
    runtime
        .restart_required("engine", |c| c.engine, "requires a new process")
        .unwrap();
    runtime.attach(hub.handle()).unwrap();
    loader.publish(config(3));
    hub.handle().settle().await.unwrap();
    runtime.settle(&hub.handle()).await.unwrap();
    let diagnostic = diagnostics.recv().await.unwrap();
    assert_eq!(diagnostic.section, "engine");
    assert!(diagnostic.message.contains("restart required"));
    runtime.close().await;
    hub.close().await;
}

#[tokio::test(start_paused = true)]
async fn a_stalled_or_panicking_factory_preserves_the_active_generation() {
    let mut fixture = Fixture::new(Retirement::Drain);
    fixture.stall = true;
    let loader = MemoryLoader::new(config(1));
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let mut runtime = Runtime::new(config(1), ["engine"]);
    let engine = runtime
        .register("engine", |c| c.engine, fixture.clone())
        .await
        .unwrap();
    runtime.attach(hub.handle()).unwrap();
    for value in [2, 17] {
        loader.publish(config(value));
        hub.handle().settle().await.unwrap();
        let error = runtime.settle(&hub.handle()).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains(if value == 2 { "timed out" } else { "panicked" })
        );
        assert_eq!(*engine.pin().unwrap(), 1);
    }
    runtime.close().await;
    hub.close().await;
}

#[tokio::test]
async fn dropping_a_runtime_also_revokes_handles_and_retires_instances() {
    let fixture = Fixture::new(Retirement::Drain);
    let mut runtime = Runtime::new(config(1), ["engine"]);
    let engine = runtime
        .register("engine", |c| c.engine, fixture.clone())
        .await
        .unwrap();
    drop(runtime);
    until(|| engine.pin().is_err() && *fixture.cleaned.lock().unwrap() == [1]).await;
}

#[tokio::test]
async fn cancelled_initial_construction_does_not_leave_a_phantom_owner() {
    let mut fixture = Fixture::new(Retirement::Drain);
    fixture.stall = true;
    let hub = ConfigHub::start(MemoryLoader::new(config(2)))
        .await
        .unwrap();
    let mut runtime = Runtime::new(config(2), ["engine"]);
    {
        let registration = runtime.register("engine", |c| c.engine, fixture.clone());
        tokio::pin!(registration);
        tokio::select! {
            _ = fixture.entered.notified() => {},
            _ = &mut registration => panic!("fixture unexpectedly completed"),
        }
    }
    assert!(
        runtime
            .attach(hub.handle())
            .unwrap_err()
            .to_string()
            .contains("unowned")
    );
    runtime
        .register("engine", |c| c.engine, Values(Ok::<_, anyhow::Error>))
        .await
        .unwrap();
    runtime.attach(hub.handle()).unwrap();
    runtime.settle(&hub.handle()).await.unwrap();
    runtime.close().await;
    hub.close().await;
}

#[tokio::test]
async fn projection_settles_after_publication_and_skips_unrelated_edits() {
    let loader = MemoryLoader::new(config(1));
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let mut runtime = Runtime::new(config(1), ["engine", "other"]);
    let built = Arc::new(Mutex::new(Vec::new()));
    let builds = built.clone();
    let values = runtime
        .project(
            "engine",
            |c| c.engine,
            move |value| {
                builds.lock().unwrap().push(value);
                value % 2
            },
        )
        .unwrap();
    runtime
        .restart_required("other", |c| c.other, "fixture")
        .unwrap();
    runtime.attach(hub.handle()).unwrap();
    runtime.settle(&hub.handle()).await.unwrap();
    assert_eq!(*built.lock().unwrap(), [1]);
    for (engine, other) in [(2, 0), (2, 1), (4, 1)] {
        loader.publish(Config { engine, other });
        hub.handle().settle().await.unwrap();
        runtime.settle(&hub.handle()).await.unwrap();
        assert_eq!(*values.borrow(), engine % 2);
    }
    assert_eq!(*built.lock().unwrap(), [1, 2, 4]);
    runtime.close().await;
    hub.close().await;
}

#[tokio::test]
async fn shutdown_reports_cleanup_errors_and_panics() {
    for value in [19, 23] {
        let fixture = Fixture::new(Retirement::Revoke);
        let mut runtime = Runtime::new(config(value), ["engine"]);
        let engine = runtime
            .register("engine", |c| c.engine, fixture.clone())
            .await
            .unwrap();
        let mut diagnostics = runtime.diagnostics();
        runtime.close().await;
        assert!(engine.pin().is_err());
        assert_eq!(*fixture.cleaned.lock().unwrap(), [value]);
        let diagnostic = diagnostics.try_recv().unwrap();
        assert_eq!(diagnostic.section, "engine");
        assert!(diagnostic.message.starts_with("component cleanup"));
        assert!(diagnostic.message.chars().count() <= 512);
    }
}
