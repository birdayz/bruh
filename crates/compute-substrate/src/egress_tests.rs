use super::*;
use crate::egress::{CreatePolicy, web_policy};

#[test]
fn web_egress_wire_matches_upstream_schema() {
    let (p, _) = fixture();
    assert_eq!(
        CreatePolicy {
            actor: Some(p.object(&p.actor_name("source").unwrap())),
            policy: Some(web_policy("bruh")),
        }
        .encode_to_vec(),
        golden("create_web_egress")
    );
}

#[tokio::test]
async fn new_policy_is_installed_and_create_retry_does_not_replace_it() {
    let (mut p, f) = fixture();
    p.config.web_egress = true;
    let mut policy = web_policy("bruh");
    policy.metadata = Some(meta("default".into()));
    for retry in [false, true] {
        f.reply("GetActorTemplate", template());
        f.reply("GetActor", actor(&p, "source", RUNNING));
        if !retry {
            f.error("GetActorEgressPolicy", tonic::Code::NotFound);
            f.reply("CreateActorEgressPolicy", policy.clone());
        } else {
            f.reply("GetActorEgressPolicy", policy.clone());
        }
        p.create("source").await.unwrap();
    }
    f.done();
    let request: CreatePolicy = f.request("CreateActorEgressPolicy");
    assert_eq!(
        request.actor,
        Some(p.object(&p.actor_name("source").unwrap()))
    );
    assert_eq!(request.policy.unwrap().rules, policy.rules);
}

#[tokio::test]
async fn policy_collision_is_re_read_but_never_overwritten() {
    let (mut p, f) = fixture();
    p.config.web_egress = true;
    let mut policy = web_policy("bruh");
    policy.metadata = Some(meta("default".into()));
    f.error("GetActorEgressPolicy", tonic::Code::NotFound);
    f.error("CreateActorEgressPolicy", tonic::Code::AlreadyExists);
    f.reply("GetActorEgressPolicy", policy.clone());
    p.ensure_web_egress("source").await.unwrap();
    policy.rules.clear();
    f.reply("GetActorEgressPolicy", policy);
    assert!(
        p.ensure_web_egress("source")
            .await
            .unwrap_err()
            .to_string()
            .contains("refusing to overwrite")
    );
    f.done();
}

#[tokio::test]
async fn egress_setup_errors_do_not_report_ready_or_delete_the_actor() {
    let (mut p, f) = fixture();
    p.config.web_egress = true;
    f.reply("GetActorTemplate", template());
    f.reply("GetActor", actor(&p, "source", RUNNING));
    f.error("GetActorEgressPolicy", tonic::Code::NotFound);
    f.error("CreateActorEgressPolicy", tonic::Code::PermissionDenied);
    assert!(format!("{:#}", p.create("source").await.unwrap_err()).contains("egress setup failed"));
    f.done();
}

#[tokio::test]
async fn egress_is_opt_in_and_keeps_unknown_policy_effects() {
    let (mut p, f) = fixture();
    p.ensure_web_egress("source").await.unwrap();
    p.config.web_egress = true;
    let mut policy = web_policy("bruh");
    policy.metadata = Some(meta("default".into()));
    // An unknown length-delimited effect must not be erased by projection.
    policy.rules[0].extend([0x4a, 0x00]);
    f.reply("GetActorEgressPolicy", policy);
    assert!(p.ensure_web_egress("source").await.is_err());
    f.done();
}
