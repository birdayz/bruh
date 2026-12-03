use super::*;
use bruh_core::action::Action;
use bruh_core::compaction::Compactor;
use bruh_core::{InterceptorCx, Item, Registry};
use pb::__buffa::oneof::action_finished_update::Result as ResultKind;
use std::sync::atomic::AtomicU8;

const REPLACE: u8 = 0;
const NOTHING: u8 = 1;
const FAIL: u8 = 2;

struct ControlledCompactor(Arc<AtomicU8>);

#[async_trait::async_trait]
impl Compactor for ControlledCompactor {
    async fn compact(
        &mut self,
        history: &[Item],
        _: &mut dyn InterceptorCx,
    ) -> anyhow::Result<Option<Vec<Item>>> {
        match self.0.load(Ordering::SeqCst) {
            REPLACE => {
                let latest = history.iter().rposition(Item::is_human_input).unwrap();
                let mut compacted = vec![Item::user_from(
                    "a real compacted checkpoint",
                    Some(bruh_core::item::MessageOrigin::Compaction),
                )];
                compacted.extend_from_slice(&history[latest..]);
                Ok(Some(compacted))
            }
            NOTHING => Ok(None),
            FAIL => anyhow::bail!("fixture refused compaction"),
            _ => unreachable!("unknown compactor mode"),
        }
    }
}

struct CompactionFactory {
    fixture: Arc<Fixture>,
    mode: Arc<AtomicU8>,
}

#[async_trait::async_trait]
impl crate::Factory for CompactionFactory {
    async fn create(&self, cwd: std::path::PathBuf) -> anyhow::Result<crate::SessionAgent> {
        let agent = Agent::new(self.provider(None)?, Registry::new(), ToolCtx { cwd })
            .with_plugin("controlled-compaction", |host| {
                host.compactor(ControlledCompactor(self.mode.clone()))
            })?;
        Ok(crate::SessionAgent {
            agent,
            resources: None,
            agents: None,
            browsers: None,
            secrets: None,
            mcp: None,
            computers: None,
        })
    }

    fn provider(&self, id: Option<&ProviderId>) -> anyhow::Result<Arc<dyn Provider>> {
        crate::Factory::provider(self.fixture.as_ref(), id)
    }

    fn providers(&self) -> Vec<crate::ProviderChoice> {
        crate::Factory::providers(self.fixture.as_ref())
    }
}

async fn snapshot(client: &Client, id: &str, cache: Vec<pb::TranscriptCursor>) -> pb::Snapshot {
    let mut watch = client
        .watch(pb::WatchRequest {
            conversation_id: id.into(),
            transcript_cache: cache,
            ..Default::default()
        })
        .await
        .unwrap();
    next_snapshot(&mut watch).await
}

fn historical_cost(snapshot: &pb::Snapshot) -> &pb::Cost {
    snapshot.agents[0].status.cost.as_option().unwrap()
}

#[tokio::test]
async fn real_compaction_invalidates_context_measurement_in_live_fresh_and_cached_watch_snapshots()
{
    let (dir, unused_server, fixture) = fixture();
    drop(unused_server);
    fixture.script.lock().unwrap()["steps"] = json!([{
        "text": "an older measured conversation turn",
        "usage": {"input": 4321, "output": 10, "reasoning": 2}
    }, {
        "text": "a measured conversation turn",
        "usage": {
            "input": 9876, "cached_input": 2345, "cache_write": 678,
            "output": 90, "reasoning": 23
        }
    }]);
    let mode = Arc::new(AtomicU8::new(FAIL));
    let factory = Arc::new(CompactionFactory {
        fixture,
        mode: mode.clone(),
    });
    let options = crate::Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.path().into(),
        dir.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    let server = Server::new(
        factory,
        Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap()),
        options,
    );
    let hosted = Hosted::start(&server, &dir.path().join("run/compaction.sock"));
    let (id, mut watch, initial) = opened(&hosted.client).await;
    assert!(initial.agents[0].status.context_tokens.is_none());
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "an older turn to compact".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    seen(&mut watch, |message| ended(message).is_some()).await;
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "measure this latest turn before compacting history".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    seen(&mut watch, |message| ended(message).is_some()).await;
    let measured = snapshot(&hosted.client, &id, vec![]).await;
    assert_eq!(measured.agents[0].status.context_tokens, Some(9876));
    let cost = historical_cost(&measured).clone();
    assert_eq!(cost.context, 9876);
    assert_eq!(cost.output, 100);
    assert_eq!(cost.steps, 2);
    assert_eq!(cost.cached_input, 2345);
    assert_eq!(cost.cache_write, 678);

    for non_compacting in [Action::Effort(Some("missing".into())), Action::InspectName] {
        let fails = matches!(non_compacting, Action::Effort(_));
        let queued = action(&hosted.client, &id, None, non_compacting)
            .await
            .unwrap();
        let updates = seen(&mut watch, |message| {
            finished(message).is_some_and(|finished| finished.action.id == queued)
        })
        .await;
        let completion = updates.last().unwrap();
        let result = &finished(completion).unwrap().result;
        if fails {
            assert!(matches!(result, Some(ResultKind::Error(error)) if error.contains("missing")));
        } else {
            assert!(matches!(result, Some(ResultKind::Name(name)) if name.is_empty()));
        }
        assert_eq!(status(completion).unwrap().context_tokens, Some(9876));
        assert_eq!(status(completion).unwrap().cost.as_option(), Some(&cost));
    }

    // Neither an unsuccessful compaction nor NothingToCompact replaces history.
    // They must retain the last main-request measurement, not merely spend.
    for compactor_mode in [FAIL, NOTHING] {
        mode.store(compactor_mode, Ordering::SeqCst);
        let queued = action(&hosted.client, &id, None, Action::Compact)
            .await
            .unwrap();
        let updates = seen(&mut watch, |message| {
            finished(message).is_some_and(|finished| finished.action.id == queued)
        })
        .await;
        let completion = updates.last().unwrap();
        let result = &finished(completion).unwrap().result;
        if compactor_mode == FAIL {
            assert!(
                matches!(result, Some(ResultKind::Error(error)) if error.contains("fixture refused compaction"))
            );
        } else {
            assert!(matches!(result, Some(ResultKind::Compact(compact)) if !compact.compacted));
        }
        assert_eq!(status(completion).unwrap().context_tokens, Some(9876));
        assert_eq!(status(completion).unwrap().cost.as_option(), Some(&cost));
        let current = snapshot(&hosted.client, &id, vec![]).await;
        assert_eq!(current.agents[0].status.context_tokens, Some(9876));
        assert_eq!(historical_cost(&current), &cost);
    }

    mode.store(REPLACE, Ordering::SeqCst);
    let queued = action(&hosted.client, &id, None, Action::Compact)
        .await
        .unwrap();
    let updates = seen(&mut watch, |message| {
        finished(message).is_some_and(|finished| finished.action.id == queued)
    })
    .await;
    let completion = updates.last().unwrap();
    assert!(
        matches!(
            &finished(completion).unwrap().result,
            Some(ResultKind::Compact(compact))
                if compact.compacted && compact.before == 4 && compact.after == 3
                    && compact.introduced.len() == 1
        ),
        "unexpected compaction completion: {:?}",
        finished(completion).unwrap().result,
    );
    assert!(status(completion).unwrap().context_tokens.is_none());
    assert_eq!(status(completion).unwrap().cost.as_option(), Some(&cost));

    // A new attachment must not revive the old size before any further Usage.
    let fresh = snapshot(&hosted.client, &id, vec![]).await;
    assert!(fresh.agents[0].status.context_tokens.is_none());
    assert_eq!(historical_cost(&fresh), &cost);
    let root = &fresh.agents[0];
    let cursor = pb::TranscriptCursor {
        agent: bruh_agents::ROOT.into(),
        epoch: root.transcript_epoch,
        start: root.transcript_start,
        end: root.transcript_start + root.transcript.len() as u64,
        revision: root.transcript_revision,
        ..Default::default()
    };
    let replacement = snapshot(&hosted.client, &id, vec![cursor]).await;
    assert!(replacement.agents[0].transcript_resumed);
    assert!(replacement.agents[0].status.context_tokens.is_none());
    assert_eq!(historical_cost(&replacement), &cost);
    assert!(replacement.running_turn.is_none());
    hosted.finish(&server).await;
}
