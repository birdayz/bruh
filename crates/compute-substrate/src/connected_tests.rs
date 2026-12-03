use super::*;

fn start(p: &Substrate, f: &Fixture) {
    f.error("GetTag", tonic::Code::NotFound);
    f.reply("GetActorTemplate", template());
    f.reply("GetActor", actor(p, "source", RUNNING));
}
#[tokio::test]
async fn connected_snapshot_fences_capture_and_releases_same_owner_after_resume() {
    let (mut p, f) = fixture();
    p.config.connected_snapshots = true;
    assert!(p.capabilities().snapshot_connected);
    start(&p, &f);
    f.reply("AcquireCheckpoint", Empty {});
    f.reply("SuspendActor", envelope(actor(&p, "source", SUSPENDED)));
    f.reply("CreateTag", tag(&p, "source", "base"));
    f.reply("ResumeActor", envelope(actor(&p, "source", RUNNING)));
    f.reply("ReleaseCheckpoint", Empty {});
    p.snapshot("source", "base").await.unwrap();
    f.done();
    let requests = f.requests.lock().unwrap();
    let acquired = &requests
        .iter()
        .find(|(m, _)| *m == "AcquireCheckpoint")
        .unwrap()
        .1;
    let released = &requests
        .iter()
        .find(|(m, _)| *m == "ReleaseCheckpoint")
        .unwrap()
        .1;
    assert_eq!(acquired, released);
    assert!(
        std::str::from_utf8(acquired)
            .unwrap()
            .starts_with("00000000-0000-0000-0000-000000000001:")
    );
}
#[tokio::test]
async fn busy_checkpoint_never_suspends_or_cancels_work() {
    let (mut p, f) = fixture();
    p.config.connected_snapshots = true;
    start(&p, &f);
    f.error("AcquireCheckpoint", tonic::Code::FailedPrecondition);
    assert!(p.snapshot("source", "base").await.is_err());
    f.done();
}
#[tokio::test]
async fn uncertain_suspend_or_resume_keeps_admission_closed_for_recovery() {
    for stage in ["SuspendActor", "ResumeActor", "ReleaseCheckpoint"] {
        let (mut p, f) = fixture();
        p.config.connected_snapshots = true;
        start(&p, &f);
        f.reply("AcquireCheckpoint", Empty {});
        if stage == "SuspendActor" {
            f.error(stage, tonic::Code::DeadlineExceeded);
        } else {
            f.reply("SuspendActor", envelope(actor(&p, "source", SUSPENDED)));
            f.reply("CreateTag", tag(&p, "source", "base"));
            if stage == "ResumeActor" {
                f.error(stage, tonic::Code::Unavailable);
            } else {
                f.reply("ResumeActor", envelope(actor(&p, "source", RUNNING)));
                f.error(stage, tonic::Code::Unavailable);
            }
        }
        let error = format!("{:#}", p.snapshot("source", "base").await.unwrap_err());
        assert!(
            error.contains("checkpoint ") && error.contains("do not release"),
            "{error}"
        );
        f.done();
    }
}
#[tokio::test]
async fn tag_failure_still_resumes_and_releases_admission() {
    let (mut p, f) = fixture();
    p.config.connected_snapshots = true;
    start(&p, &f);
    f.reply("AcquireCheckpoint", Empty {});
    f.reply("SuspendActor", envelope(actor(&p, "source", SUSPENDED)));
    f.error("CreateTag", tonic::Code::Unavailable);
    f.reply("ResumeActor", envelope(actor(&p, "source", RUNNING)));
    f.reply("ReleaseCheckpoint", Empty {});
    assert!(p.snapshot("source", "base").await.is_err());
    f.done();
}
#[tokio::test]
async fn cancelled_capture_does_not_release_a_potentially_inflight_checkpoint() {
    struct Blocked {
        inner: Arc<Fixture>,
        entered: tokio::sync::Notify,
    }
    #[async_trait::async_trait]
    impl rpc::Rpc for Blocked {
        async fn call(&self, method: &'static str, payload: Vec<u8>) -> Result<Vec<u8>> {
            let reply = rpc::Rpc::call(&*self.inner, method, payload).await?;
            if method == "SuspendActor" {
                self.entered.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(reply)
        }
    }
    let (mut p, f) = fixture();
    p.config.connected_snapshots = true;
    start(&p, &f);
    f.reply("AcquireCheckpoint", Empty {});
    f.reply("SuspendActor", envelope(actor(&p, "source", SUSPENDED)));
    let blocked = Arc::new(Blocked {
        inner: f.clone(),
        entered: tokio::sync::Notify::new(),
    });
    p.rpc = blocked.clone();
    let capture = tokio::spawn(async move { p.snapshot("source", "base").await });
    blocked.entered.notified().await;
    capture.abort();
    assert!(capture.await.unwrap_err().is_cancelled());
    f.done();
    assert!(
        !f.requests
            .lock()
            .unwrap()
            .iter()
            .any(|(m, _)| *m == "ReleaseCheckpoint")
    );
}
