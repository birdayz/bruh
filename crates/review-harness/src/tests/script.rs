//! The `review` namespace from a script: one call, and plan → edit → execute.
use super::*;

fn script_call(source: &str) -> Item {
    Item::ToolCall {
        id: "s1".into(),
        name: "script".into(),
        args: json!({ "source": source }).to_string(),
        opaque: None,
    }
}

/// Runs `source` as the root's script and returns the script's value.
async fn run_script(s: &mut Session, source: &str) -> Value {
    s.provider.root_steps(vec![
        vec![script_call(source)],
        vec![Item::assistant("Reviewed.")],
    ]);
    let (tx, _rx) = bruh_core::event::channel();
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        s.root.run("review it", &tx),
    )
    .await
    .expect("the script never finished")
    .unwrap();
    let output = s
        .root
        .items()
        .iter()
        .find_map(|item| match item {
            Item::ToolResult { id, output, .. } if id == "s1" => Some(output.clone()),
            _ => None,
        })
        .expect("the script's result");
    // The scripts return JSON text.
    serde_json::from_str(&output).unwrap_or(Value::String(output.into()))
}

#[tokio::test]
async fn a_script_reviews_in_one_call() {
    let mut s = session(
        Behaviour {
            finding: Some("high"),
            verdict: "refuted",
            ..Behaviour::default()
        },
        true,
    );
    let value = run_script(
        &mut s,
        "const review = await globalThis.review.execute({target: 'HEAD'});\
         return JSON.stringify({verdict: review.verdict, md: review.report_md, run: review.run, \
                 status: review.report.findings[0].status});",
    )
    .await;
    assert_eq!(value["verdict"], "ACK", "{value}");
    assert_eq!(value["status"], "refuted");
    assert!(
        value["md"]
            .as_str()
            .unwrap()
            .contains("bruh-code-review: ACK")
    );
    assert!(
        PathBuf::from(value["run"].as_str().unwrap())
            .join("report.json")
            .is_file()
    );
    assert!(s.agents.entries().is_empty(), "its agents are deleted");
    // The reviewers' and the verifier's answers resolved the review, not the inbox.
    assert!(s.inbox_replies().is_empty(), "{:?}", s.inbox_replies());
}

#[tokio::test]
async fn a_script_plans_changes_a_model_and_executes() {
    let mut s = session(
        Behaviour {
            finding: Some("high"),
            verdict: "confirmed",
            ..Behaviour::default()
        },
        true,
    );
    let value = run_script(
        &mut s,
        "import {review} from 'bruh';\
         const plan = await review.plan({target: 'HEAD'});\
         const mine = plan.reviewers[0].model;\
         const selected = {provider: {type: 'scripted', name: 'review-account'}, model: 'scripted-2', effort: 'high'};\
         plan.reviewers[0].model = selected;\
         plan.verifier = selected;\
         const done = await review.execute(plan, {verify: true});\
         let refused = null;\
         try { plan.reviewers[0].scope = []; await review.execute(plan); }\
         catch (e) { refused = e.message; }\
         return JSON.stringify({mine, reviewer: done.report.lenses[0].reviewer, verifier: done.report.verifier, verdict: done.verdict, refused});",
    )
    .await;
    assert_eq!(
        value["mine"],
        json!({"provider": {"type": "scripted", "name": "default"}, "model": "scripted-1"}),
        "the plan defaults to the calling agent's model"
    );
    assert_eq!(value["reviewer"], "scripted/review-account/scripted-2 high");
    assert_eq!(value["verifier"], "scripted/review-account/scripted-2 high");
    assert_eq!(value["verdict"], "NAK");
    s.assert_alternate_review_requests_and_persistence(2);
    assert!(
        value["refused"]
            .as_str()
            .unwrap()
            .contains("does not match its digest"),
        "{value}"
    );
}
