//! Offline scripted API fixtures: never contact a control plane or create actors.
#[path = "connected_tests.rs"]
mod connected;
#[path = "egress_tests.rs"]
mod egress;
use super::*;
use std::{collections::VecDeque, sync::Mutex};

struct Step {
    method: &'static str,
    reply: Result<Vec<u8>>,
}
#[derive(Default)]
struct Fixture {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<(&'static str, Vec<u8>)>>,
}
impl Fixture {
    fn reply(&self, method: &'static str, reply: impl Message) {
        self.steps.lock().unwrap().push_back(Step {
            method,
            reply: Ok(reply.encode_to_vec()),
        });
    }
    fn error(&self, method: &'static str, code: tonic::Code) {
        self.steps.lock().unwrap().push_back(Step {
            method,
            reply: Err(tonic::Status::new(code, "fixture").into()),
        });
    }
    fn done(&self) {
        assert!(
            self.steps.lock().unwrap().is_empty(),
            "unconsumed RPC fixture"
        );
    }
    fn request<M: Message + Default>(&self, method: &str) -> M {
        let requests = self.requests.lock().unwrap();
        M::decode(
            requests
                .iter()
                .find(|(m, _)| *m == method)
                .unwrap()
                .1
                .as_slice(),
        )
        .unwrap()
    }
}
#[async_trait::async_trait]
impl rpc::Rpc for Fixture {
    async fn call(&self, method: &'static str, payload: Vec<u8>) -> Result<Vec<u8>> {
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected RPC");
        assert_eq!(method, step.method);
        self.requests.lock().unwrap().push((method, payload));
        step.reply
    }
}
#[async_trait::async_trait]
impl connection::Quiescence for Fixture {
    async fn acquire(&self, _: &Config, _: &str, uid: &str, nonce: &str) -> Result<()> {
        rpc::Rpc::call(
            self,
            "AcquireCheckpoint",
            format!("{uid}:{nonce}").into_bytes(),
        )
        .await?;
        Ok(())
    }
    async fn release(&self, _: &Config, _: &str, uid: &str, nonce: &str) -> Result<()> {
        rpc::Rpc::call(
            self,
            "ReleaseCheckpoint",
            format!("{uid}:{nonce}").into_bytes(),
        )
        .await?;
        Ok(())
    }
    async fn ensure_idle(&self, _: &Config, _: &str) -> Result<()> {
        rpc::Rpc::call(self, "EnsureIdle", vec![]).await?;
        Ok(())
    }
}
fn config() -> Config {
    serde_json::from_value(serde_json::json!({
        "api_url":"https://api.example.test", "gateway_url":"https://actors.example.test",
        "atespace":"bruh", "template":"dev", "api_token_file":"/private/api-token",
        "sandbox_token_file":"/private/execution-token"
    }))
    .unwrap()
}
fn fixture() -> (Substrate, Arc<Fixture>) {
    let rpc = Arc::new(Fixture::default());
    let mut provider = Substrate::new("test".into(), config()).unwrap();
    provider.rpc = rpc.clone();
    provider.quiescence = rpc.clone();
    (provider, rpc)
}
fn meta(name: String) -> Metadata {
    Metadata {
        atespace: "bruh".into(),
        name,
        uid: "00000000-0000-0000-0000-000000000001".into(),
        version: 7,
        create_time: Some(prost_types::Timestamp {
            seconds: 1700000000,
            nanos: 0,
        }),
    }
}
fn template() -> Template {
    Template {
        metadata: Some(meta("dev".into())),
        snapshot_config: Some(SnapshotConfig { on_commit: 1 }),
        volumes: vec![],
    }
}
fn actor(p: &Substrate, request: &str, state: i32) -> Actor {
    Actor {
        metadata: Some(meta(p.actor_name(request).unwrap())),
        actor_template: Some(p.object("dev")),
        source_tag: None,
        status: Some(ActorStatus {
            state,
            snapshot: None,
        }),
    }
}
fn tag(p: &Substrate, source: &str, name: &str) -> Tag {
    Tag {
        metadata: Some(meta(p.actor_name(name).unwrap())),
        source_actor: Some(p.object(&p.actor_name(source).unwrap())),
        scope: 1,
        status: Some(TagStatus {
            template_uid: meta("dev".into()).uid,
            snapshot: Some(ExternalSnapshot {
                uri: "s3://private/fixture".into(),
                scope: 1,
                template_uid: meta("dev".into()).uid,
            }),
        }),
    }
}
fn envelope(actor: Actor) -> ActorEnvelope {
    ActorEnvelope { actor: Some(actor) }
}

pub(super) fn golden(name: &str) -> Vec<u8> {
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/wire.json")).unwrap();
    let hex = fixtures[name].as_str().unwrap();
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}
#[test]
fn projection_matches_independently_encoded_upstream_schema_fixtures() {
    let (p, _) = fixture();
    assert_eq!(
        Actor::decode(golden("actor").as_slice()).unwrap(),
        actor(&p, "source", RUNNING)
    );
    assert_eq!(
        Tag::decode(golden("tag").as_slice()).unwrap(),
        tag(&p, "source", "base")
    );
    // Unknown container/storage fields are ignored, not re-emitted in updates.
    assert_eq!(
        Template::decode(golden("template").as_slice()).unwrap(),
        template()
    );
    assert_eq!(
        ActorEnvelope::decode(golden("resume_actor").as_slice()).unwrap(),
        envelope(actor(&p, "source", RUNNING))
    );
    let source = p.actor_name("source").unwrap();
    let base = p.actor_name("base").unwrap();
    assert_eq!(p.request(&source).encode_to_vec(), golden("get_actor"));
    let metadata = |name| {
        Some(Metadata {
            atespace: "bruh".into(),
            name,
            ..Default::default()
        })
    };
    let create = ActorEnvelope {
        actor: Some(Actor {
            metadata: metadata(source.clone()),
            actor_template: Some(p.object("dev")),
            source_tag: Some(p.object(&base)),
            status: None,
        }),
    };
    assert_eq!(create.encode_to_vec(), golden("create_actor"));
    let options = Some(DeleteOptions {
        version: 7,
        uid: meta(String::new()).uid,
    });
    assert_eq!(
        DeleteActor {
            actor: Some(p.object(&source)),
            any_state: true,
            options: options.clone()
        }
        .encode_to_vec(),
        golden("delete_actor")
    );
    assert_eq!(
        TagEnvelope {
            tag: Some(Tag {
                metadata: metadata(base.clone()),
                scope: 1,
                source_actor: Some(p.object(&source)),
                status: None
            })
        }
        .encode_to_vec(),
        golden("create_tag")
    );
    assert_eq!(
        DeleteTag {
            tag: Some(p.object(&base)),
            options
        }
        .encode_to_vec(),
        golden("delete_tag")
    );
    assert_eq!(
        ListRequest {
            atespace: "bruh".into(),
            page_size: 100,
            page_token: "next".into()
        }
        .encode_to_vec(),
        golden("list_actors")
    );
}

#[test]
fn endpoint_and_identity_validation_is_fail_closed() {
    let good = config();
    good.validate().unwrap();
    for name in ["", "../invalid", "control\ncharacter"] {
        assert!(Substrate::new(name.into(), good.clone()).is_err());
    }
    let mut spelling = good.clone();
    spelling.api_url = "https://API.EXAMPLE.TEST:443/".into();
    assert!(spelling.same_snapshot_scope(&good));
    spelling.atespace = "different".into();
    assert!(!spelling.same_snapshot_scope(&good));
    for url in [
        "http://host",
        "https://user:secret@host",
        "https://host/path",
        "https://host/?token=x",
        "https://host/#x",
        "file:///tmp/socket",
    ] {
        let mut bad = good.clone();
        bad.api_url = url.into();
        assert!(bad.validate().is_err(), "{url}");
    }
    let mut plain = good.clone();
    plain.allow_http = true;
    plain.api_url = "http://100.64.0.1:8081".into();
    plain.validate().unwrap();
    for name in [
        "",
        "../other",
        "Upper",
        "has.dot",
        "bad_underscore",
        "-start",
        "end-",
    ] {
        assert!(config::dns_name(name).is_err(), "{name}");
    }
    let (p, _) = fixture();
    assert!(p.actor_name(&"x".repeat(63)).is_err());
    for id in [
        "mutable-tag",
        "substrate:other:x:abcd",
        "substrate:bruh:foreign:abcd",
    ] {
        assert!(p.parse_snapshot(id).is_err());
    }
    let mut bad = good.clone();
    bad.api_token_file = "relative".into();
    assert!(bad.validate().is_err());
    bad = good.clone();
    bad.sandbox_token_file = bad.api_token_file.clone();
    assert!(bad.validate().is_err());
    bad = good;
    bad.timeout_secs = 1801;
    assert!(bad.validate().is_err());
}

#[tokio::test]
async fn credential_reads_are_bounded_and_validate_contents() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("credential");
    for bad in [
        vec![b'x'; 8193],
        b" \n".to_vec(),
        b"a b".to_vec(),
        vec![255],
    ] {
        tokio::fs::write(&path, bad).await.unwrap();
        assert!(config::token(&path).await.is_err());
    }
    tokio::fs::write(&path, b"valid-token\n").await.unwrap();
    assert_eq!(config::token(&path).await.unwrap(), "valid-token");
}

#[tokio::test]
async fn create_is_idempotent_and_resumes_without_recreation() {
    let (p, f) = fixture();
    f.reply("GetActorTemplate", template());
    f.error("GetActor", tonic::Code::NotFound);
    f.reply("CreateActor", actor(&p, "source", SUSPENDED));
    f.reply("ResumeActor", envelope(actor(&p, "source", RUNNING)));
    assert_eq!(p.create("source").await.unwrap().state, "running");
    let request: ActorEnvelope = f.request("CreateActor");
    let created = request.actor.unwrap();
    assert_eq!(
        created.metadata.unwrap().name,
        p.actor_name("source").unwrap()
    );
    assert_eq!(created.actor_template, Some(p.object("dev")));
    assert!(created.source_tag.is_none());
    f.reply("GetActorTemplate", template());
    f.reply("GetActor", actor(&p, "source", RUNNING));
    p.create("source").await.unwrap();
    f.done();
}

#[tokio::test]
async fn create_collision_is_checked_but_uncertain_failures_are_not_replayed() {
    let (p, f) = fixture();
    f.reply("GetActorTemplate", template());
    f.error("GetActor", tonic::Code::NotFound);
    f.error("CreateActor", tonic::Code::AlreadyExists);
    f.reply("GetActor", actor(&p, "source", RUNNING));
    p.create("source").await.unwrap();
    f.reply("GetActorTemplate", template());
    f.error("GetActor", tonic::Code::NotFound);
    f.error("CreateActor", tonic::Code::Unavailable);
    assert!(format!("{:#}", p.create("source").await.unwrap_err()).contains("uncertain"));
    f.done();
}

#[tokio::test]
async fn foreign_template_origin_and_crashed_actors_are_not_adopted() {
    let (p, f) = fixture();
    let mut foreign = actor(&p, "source", RUNNING);
    foreign.actor_template = Some(p.object("other"));
    let mut wrong_origin = actor(&p, "source", RUNNING);
    wrong_origin.source_tag = Some(p.object("external"));
    for bad in [foreign, wrong_origin, actor(&p, "source", 7)] {
        f.reply("GetActorTemplate", template());
        f.reply("GetActor", bad);
        assert!(p.create("source").await.is_err());
    }
    f.done();
}

#[tokio::test]
async fn delete_uses_uid_and_version_and_missing_is_idempotent() {
    let (p, f) = fixture();
    f.reply("GetActor", actor(&p, "source", RUNNING));
    f.reply("DeleteActor", actor(&p, "source", 8));
    p.delete("source").await.unwrap();
    let request: DeleteActor = f.request("DeleteActor");
    assert!(request.any_state);
    assert_eq!(
        request.options,
        Some(DeleteOptions {
            version: 7,
            uid: meta("x".into()).uid
        })
    );
    f.error("GetActor", tonic::Code::NotFound);
    p.delete("source").await.unwrap();
    f.done();
}

#[tokio::test]
async fn snapshot_suspends_tags_resumes_and_retry_never_recaptures() {
    let (p, f) = fixture();
    let captured = tag(&p, "source", "base");
    f.error("GetTag", tonic::Code::NotFound);
    f.reply("GetActorTemplate", template());
    f.reply("GetActor", actor(&p, "source", RUNNING));
    f.reply("EnsureIdle", Empty {});
    f.reply("SuspendActor", envelope(actor(&p, "source", SUSPENDED)));
    f.reply("CreateTag", captured.clone());
    f.reply("ResumeActor", envelope(actor(&p, "source", RUNNING)));
    let snapshot = p.snapshot("source", "base").await.unwrap();
    assert_eq!(snapshot.name, "base");
    let request: TagEnvelope = f.request("CreateTag");
    assert_eq!(request.tag.unwrap().source_actor, captured.source_actor);
    f.reply("GetTag", captured);
    assert_eq!(p.snapshot("source", "base").await.unwrap(), snapshot);
    f.done();
}

#[tokio::test]
async fn live_execution_sessions_block_snapshot_before_suspension() {
    let (p, f) = fixture();
    f.error("GetTag", tonic::Code::NotFound);
    f.reply("GetActorTemplate", template());
    f.reply("GetActor", actor(&p, "source", RUNNING));
    f.error("EnsureIdle", tonic::Code::FailedPrecondition);
    assert!(p.snapshot("source", "base").await.is_err());
    f.done();
}

#[tokio::test]
async fn snapshot_errors_attempt_resume_but_report_uncertain_outcomes() {
    for resume_fails in [false, true] {
        let (p, f) = fixture();
        f.error("GetTag", tonic::Code::NotFound);
        f.reply("GetActorTemplate", template());
        f.reply("GetActor", actor(&p, "source", RUNNING));
        f.reply("EnsureIdle", Empty {});
        f.reply("SuspendActor", envelope(actor(&p, "source", SUSPENDED)));
        f.error("CreateTag", tonic::Code::DeadlineExceeded);
        if resume_fails {
            f.error("ResumeActor", tonic::Code::Unavailable);
        } else {
            f.reply("ResumeActor", envelope(actor(&p, "source", RUNNING)));
        }
        let error = format!("{:#}", p.snapshot("source", "base").await.unwrap_err());
        assert!(error.contains(if resume_fails {
            "resume failed"
        } else {
            "uncertain"
        }));
        f.done();
    }
}

#[tokio::test]
async fn suspended_snapshot_does_not_resume_source_and_unsupported_storage_is_refused() {
    let (p, f) = fixture();
    let mut data = template();
    data.snapshot_config.as_mut().unwrap().on_commit = 2;
    let mut external = template();
    external.volumes.push(Volume {
        external: Some(Empty {}),
    });
    for unsupported in [data, external] {
        f.error("GetTag", tonic::Code::NotFound);
        f.reply("GetActorTemplate", unsupported);
        assert!(p.snapshot("source", "base").await.is_err());
    }
    f.error("GetTag", tonic::Code::NotFound);
    f.reply("GetActorTemplate", template());
    f.reply("GetActor", actor(&p, "source", SUSPENDED));
    f.reply("CreateTag", tag(&p, "source", "base"));
    p.snapshot("source", "base").await.unwrap();
    f.done();
}

#[tokio::test]
async fn incomplete_reused_and_mismatched_template_tags_are_refused() {
    let (p, f) = fixture();
    let good = tag(&p, "source", "base");
    let id = p.snapshot_info(&good).unwrap().id;
    let mut incomplete = good.clone();
    incomplete.status.as_mut().unwrap().snapshot = None;
    f.reply("GetTag", incomplete);
    assert!(p.snapshot("source", "base").await.is_err());
    let mut reused = good.clone();
    reused.metadata.as_mut().unwrap().uid = "abcd".into();
    f.reply("GetTag", reused);
    assert!(p.checked_tag(&id).await.is_err());
    let mut foreign_template = good;
    foreign_template.status.as_mut().unwrap().template_uid = "other-generation".into();
    f.reply("GetActorTemplate", template());
    f.reply("GetTag", foreign_template);
    assert!(p.create_from_snapshot("clone", &id).await.is_err());
    f.done();
}

#[tokio::test]
async fn clone_uses_pinned_origin_and_delete_checks_all_actors_and_conditional_guards() {
    let (p, f) = fixture();
    let origin = tag(&p, "source", "base");
    let id = p.snapshot_info(&origin).unwrap().id;
    let mut clone = actor(&p, "clone", RUNNING);
    clone.source_tag = Some(p.object(&p.actor_name("base").unwrap()));
    f.reply("GetActorTemplate", template());
    f.reply("GetTag", origin.clone());
    f.error("GetActor", tonic::Code::NotFound);
    f.reply("CreateActor", clone.clone());
    p.create_from_snapshot("clone", &id).await.unwrap();
    assert_eq!(
        f.request::<ActorEnvelope>("CreateActor")
            .actor
            .unwrap()
            .source_tag,
        clone.source_tag
    );
    // An actor outside our name prefix still protects its borrowed snapshot.
    clone.metadata.as_mut().unwrap().name = "external-controller-actor".into();
    f.reply("GetTag", origin.clone());
    f.reply("GetTag", origin.clone());
    f.reply(
        "ListActors",
        Actors {
            actors: vec![],
            next: "page-2".into(),
        },
    );
    f.reply(
        "ListActors",
        Actors {
            actors: vec![clone],
            next: String::new(),
        },
    );
    assert!(
        p.delete_snapshot(&id)
            .await
            .unwrap_err()
            .to_string()
            .contains("referenced")
    );
    f.reply("GetTag", origin.clone());
    f.reply("GetTag", origin.clone());
    f.reply("ListActors", Actors::default());
    f.reply("DeleteTag", origin);
    p.delete_snapshot(&id).await.unwrap();
    assert_eq!(
        f.request::<DeleteTag>("DeleteTag").options,
        Some(DeleteOptions {
            version: 7,
            uid: meta("x".into()).uid
        })
    );
    f.done();
}

#[tokio::test]
async fn pagination_filters_ownership_and_rejects_cycles_and_rpc_errors() {
    let (p, f) = fixture();
    let mut foreign = actor(&p, "source", RUNNING);
    foreign.metadata.as_mut().unwrap().name = "not-ours".into();
    f.reply(
        "ListActors",
        Actors {
            actors: vec![foreign],
            next: "next".into(),
        },
    );
    f.reply(
        "ListActors",
        Actors {
            actors: vec![actor(&p, "source", RUNNING)],
            next: String::new(),
        },
    );
    assert_eq!(p.list().await.unwrap().len(), 1);
    for _ in 0..2 {
        f.reply(
            "ListTags",
            Tags {
                tags: vec![],
                next: "cycle".into(),
            },
        );
    }
    assert!(p.list_snapshots().await.is_err());
    f.error("ListActors", tonic::Code::PermissionDenied);
    assert!(p.list().await.is_err());
    f.done();
}
