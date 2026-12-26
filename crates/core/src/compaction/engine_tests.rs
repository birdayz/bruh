//! An agent's engine outlives generations that change no engine setting (#105).

use anyhow::bail;
use async_trait::async_trait;

use super::*;
use crate::interceptor::AuxiliaryRequest;
use crate::item::Usage;

/// Counts summary requests and fails one of them.
struct CountingCx {
    seen: usize,
    fail_at: Option<usize>,
    conversation: AuxiliaryRequest,
}

impl CountingCx {
    fn failing_at(request: usize) -> Self {
        CountingCx {
            seen: 0,
            fail_at: Some(request),
            conversation: AuxiliaryRequest {
                items: history(),
                ..Default::default()
            },
        }
    }

    fn succeeding() -> Self {
        CountingCx {
            seen: 0,
            fail_at: None,
            conversation: AuxiliaryRequest {
                items: history(),
                ..Default::default()
            },
        }
    }
}

#[async_trait]
impl InterceptorCx for CountingCx {
    async fn complete(&mut self, _request: AuxiliaryRequest) -> Result<Response> {
        self.seen += 1;
        if Some(self.seen) == self.fail_at {
            bail!("overloaded: fixture failure");
        }
        Ok(Response {
            items: vec![Item::assistant("A checkpoint of the fragment")],
            usage: Usage::default(),
            ttft: None,
        })
    }

    fn conversation(&self) -> Option<&AuxiliaryRequest> {
        Some(&self.conversation)
    }
}

/// Old work large enough for the chunked engine to take several requests.
fn history() -> Vec<Item> {
    vec![
        Item::user("Keep the repository's constraints"),
        Item::assistant("old work ".repeat(60_000)),
        Item::assistant("old answer"),
        Item::user("Finish the current work"),
        Item::assistant("recent answer"),
    ]
}

fn provider() -> crate::provider::ProviderId {
    crate::provider::ProviderId::new("test", "default")
}

fn chunked() -> Config {
    Config {
        engine: Engine::Chunked,
        ..Default::default()
    }
}

/// Summary requests a compaction that stopped at its fourth request needs to
/// finish after `between` ran, on one agent's compaction.
async fn resumed_after(between: impl FnOnce(&crate::managed::Publisher<Instance>)) -> usize {
    let (generations, publisher) = crate::managed::channel(build(chunked()));
    let compactor = SharedCompactor::managed(generations);
    let history = history();
    let error = compactor
        .compact(&history, &provider(), "model", &mut CountingCx::failing_at(4))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("retry to resume"), "{error:#}");
    between(&publisher);
    let mut retry = CountingCx::succeeding();
    compactor.compact(&history, &provider(), "model", &mut retry).await.unwrap().unwrap();
    retry.seen
}

#[tokio::test]
async fn a_trigger_or_override_edit_keeps_the_engine_and_its_resumable_progress() {
    let undisturbed = resumed_after(|_| {}).await;
    let mut fresh = CountingCx::succeeding();
    SharedCompactor::managed(crate::managed::Managed::fixed(build(chunked())))
        .compact(&history(), &provider(), "model", &mut fresh)
        .await
        .unwrap()
        .unwrap();
    assert!(
        undisturbed < fresh.seen,
        "the fixture resumes: {undisturbed} of {} requests",
        fresh.seen
    );

    let after_edit = resumed_after(|publisher| {
        let mut edited = chunked();
        edited.trigger_percent = Some(70);
        edited.overrides = vec![Override {
            provider: ProviderMatch {
                kind: "elsewhere".into(),
                name: None,
            },
            model: None,
            trigger_percent: Some(50),
            ..Default::default()
        }];
        edited.validate().unwrap();
        publisher.replace(build(edited));
    })
    .await;
    assert_eq!(
        after_edit, undisturbed,
        "a trigger-only edit resumes where the failed compaction stopped"
    );
}

#[tokio::test]
async fn an_engine_change_replaces_the_engine_when_the_next_compaction_starts() {
    let (generations, publisher) = crate::managed::channel(build(chunked()));
    let compactor = SharedCompactor::managed(generations);
    let history = history();
    compactor
        .compact(&history, &provider(), "model", &mut CountingCx::failing_at(4))
        .await
        .unwrap_err();

    // Another engine compacts once, and its own engine is built for it.
    publisher.replace(build(Config::default()));
    let mut default = CountingCx::succeeding();
    compactor.compact(&history, &provider(), "model", &mut default).await.unwrap().unwrap();
    assert_eq!(default.seen, 1, "the default engine sends one request");

    // Back to chunked: a new engine, which starts over.
    publisher.replace(build(chunked()));
    let mut restarted = CountingCx::succeeding();
    compactor.compact(&history, &provider(), "model", &mut restarted).await.unwrap().unwrap();
    let mut fresh = CountingCx::succeeding();
    SharedCompactor::managed(crate::managed::Managed::fixed(build(chunked())))
        .compact(&history, &provider(), "model", &mut fresh)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restarted.seen, fresh.seen);
}
