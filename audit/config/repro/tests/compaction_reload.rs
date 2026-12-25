//! Reproduction (finding 6): the `compaction` section is one managed value
//! (crates/cli/src/configuration.rs:36-45). Any edit of it, including the
//! triggers added by #92, builds a new `Instance` and with it a new engine
//! (crates/core/src/compaction.rs:593-604), so the chunked engine's resumable
//! progress (`ChunkedCompactor.pending`, compaction.rs:653-662) is dropped.

use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use bruh_config::runtime::{Runtime, Values};
use bruh_config::{Config, ConfigHub, MemoryLoader};
use bruh_core::compaction::{self, ChunkedCompactor, Engine};
use bruh_core::interceptor::{AuxiliaryRequest, InterceptorCx};
use bruh_core::{Compactor, Item, Response, Usage};

/// The registration of crates/cli/src/configuration.rs:36-45, verbatim.
async fn register(
    runtime: &mut Runtime<Config>,
) -> bruh_core::managed::Managed<compaction::Instance> {
    runtime
        .register(
            "compaction",
            |c: &Config| c.compaction.clone(),
            Values(|config: compaction::Config| {
                config.validate()?;
                Ok(compaction::build(config))
            }),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn a_trigger_only_edit_replaces_the_compactor_generation_and_its_engine() {
    let mut config = Config {
        version: 1,
        ..Config::default()
    };
    config.compaction.engine = Engine::Chunked;
    let loader = MemoryLoader::new(config.clone());
    let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
        .await
        .unwrap();
    let handle = hub.handle();
    let mut runtime = Runtime::new((*handle.current().value).clone(), ["compaction"]);
    let compactor = register(&mut runtime).await;
    runtime.attach(handle.clone()).unwrap();
    runtime.settle(&handle).await.unwrap();

    // Held so the two generations are alive together and their addresses comparable.
    let original = compactor.pin().unwrap();

    // An unrelated edit keeps the generation (and the engine's state).
    config.agents.max_live = 7;
    loader.publish(config.clone());
    handle.settle().await.unwrap();
    runtime.settle(&handle).await.unwrap();
    assert!(
        std::ptr::eq(&*original, &*compactor.pin().unwrap()),
        "an unrelated edit must not rebuild the compactor"
    );

    // Only the trigger changes: same engine kind, same structured_output.
    config.compaction.trigger_percent = Some(70);
    loader.publish(config.clone());
    handle.settle().await.unwrap();
    runtime.settle(&handle).await.unwrap();
    let replaced = compactor.pin().unwrap();
    eprintln!(
        "after trigger_percent 80 -> 70: same instance = {}",
        std::ptr::eq(&*original, &*replaced)
    );
    assert!(
        !std::ptr::eq(&*original, &*replaced),
        "expected a new Instance: the engine, a field of it, is rebuilt too"
    );

    // Adding an override for a provider this conversation does not even use.
    config.compaction.overrides = vec![compaction::Override {
        provider: compaction::ProviderMatch {
            kind: "elsewhere".into(),
            name: None,
        },
        model: None,
        trigger_percent: Some(50),
        trigger_tokens: None,
    }];
    loader.publish(config);
    handle.settle().await.unwrap();
    runtime.settle(&handle).await.unwrap();
    assert!(!std::ptr::eq(&*replaced, &*compactor.pin().unwrap()));

    drop(original);
    drop(replaced);
    runtime.close().await;
    hub.close().await;
}

/// Counts summary requests and fails one of them.
struct CountingCx {
    seen: usize,
    fail_at: Option<usize>,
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
}

fn history() -> Vec<Item> {
    vec![
        Item::user("Keep the repository's constraints"),
        Item::assistant("old work ".repeat(60_000)),
        Item::assistant("old answer"),
        Item::user("Finish the current work"),
        Item::assistant("recent answer"),
    ]
}

/// What the dropped state costs: the engine a reload builds starts over, while
/// the engine that failed part-way resumes ("retry to resume",
/// compaction.rs:826-830).
#[tokio::test]
async fn a_fresh_engine_repeats_the_summary_requests_the_old_one_had_completed() {
    let history = history();

    // The engine that was active fails on its fourth request.
    let mut active = ChunkedCompactor::default();
    let mut failing = CountingCx {
        seen: 0,
        fail_at: Some(4),
    };
    let error = active.compact(&history, &mut failing).await.unwrap_err();
    eprintln!("first attempt: {error:#}");
    assert!(format!("{error:#}").contains("retry to resume"));

    // Retried on the same engine: it resumes.
    let mut retry = CountingCx {
        seen: 0,
        fail_at: None,
    };
    active.compact(&history, &mut retry).await.unwrap().unwrap();

    // Retried on the engine `compaction::build` makes after a section edit.
    let mut fresh: Box<dyn Compactor> = Box::new(ChunkedCompactor::default());
    let mut restart = CountingCx {
        seen: 0,
        fail_at: None,
    };
    fresh.compact(&history, &mut restart).await.unwrap().unwrap();

    eprintln!(
        "summary requests: resumed = {}, restarted = {}",
        retry.seen, restart.seen
    );
    assert_eq!(restart.seen, retry.seen + 3, "the three completed chunks are redone");
    let _ = Arc::new(());
}
