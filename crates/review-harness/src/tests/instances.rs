//! Explicit review model choices route through the selected account's leaf.

use super::*;
use bruh_agents::AgentTools;
use bruh_core::tool::ToolOut;

/// Exercise the native review tools' JSON argument parsing and forwarding,
/// independently of the script SDK's operation binding.
async fn native_review_tool(s: &Session, name: &str, args: Value) -> Value {
    let registry = bruh_core::Registry::new();
    let _definitions = registry
        .register_set(crate::ReviewTools::new(s.env.clone()).tools(s.agents.caller(ROOT)))
        .unwrap();
    let tool = registry
        .get(name)
        .expect("the review operation is registered");
    let ctx = ToolCtx {
        cwd: s.repo.path().into(),
    };
    let output = tokio::time::timeout(std::time::Duration::from_secs(60), tool.run(args, &ctx))
        .await
        .expect("the native review tool never finished");
    match output {
        ToolOut::Done(done) => {
            assert!(!done.is_error, "{name}: {}", done.text);
            serde_json::from_str(&done.text).unwrap()
        }
        ToolOut::Deferred(_) => panic!("{name} unexpectedly deferred"),
    }
}

#[tokio::test]
async fn native_review_execute_model_overrides_use_and_persist_the_other_instance() {
    let s = session(
        Behaviour {
            finding: Some("high"),
            verdict: "confirmed",
            ..Behaviour::default()
        },
        false,
    );
    let mut plan = native_review_tool(&s, "review.plan", json!({"target": "HEAD"})).await;
    assert_eq!(
        plan["reviewers"][0]["model"],
        json!({
            "provider": {"type": "scripted", "name": "default"},
            "model": "scripted-1",
        }),
        "planning starts with the caller's instance"
    );
    let selected = json!({
        "provider": {"type": "scripted", "name": "review-account"},
        "model": "scripted-2",
        "effort": "high",
    });
    plan["reviewers"][0]["model"] = selected.clone();
    plan["verifier"] = selected;
    let result = native_review_tool(
        &s,
        "review.execute",
        json!({"input": plan, "options": {"verify": true}}),
    )
    .await;
    let review = decided(serde_json::from_value(result).unwrap());
    assert_eq!(review.verdict, "NAK", "{}", review.report_md);
    assert_eq!(
        review.report.lenses[0].reviewer,
        "scripted/review-account/scripted-2 high"
    );
    assert_eq!(
        review.report.verifier,
        "scripted/review-account/scripted-2 high"
    );
    assert!(review.verifier.unwrap().valid);
    s.assert_alternate_review_requests_and_persistence(2);
    assert!(s.inbox_replies().is_empty(), "{:?}", s.inbox_replies());
}
