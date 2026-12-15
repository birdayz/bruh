use super::*;
use std::time::Duration;

/// Thinks, writes, thinks again; one redacted block streams nothing.
struct Thinks;

#[async_trait]
impl Provider for Thinks {
    fn name(&self) -> &str {
        "thinks"
    }
    fn default_model(&self) -> &str {
        "thinks-model"
    }
    async fn stream(&self, _req: Request<'_>, tx: &EventTx) -> Result<Response> {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = tx.send(Event::ReasoningDelta("Plan.".into()));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = tx.send(Event::TextDelta("Writing.".into()));
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = tx.send(Event::ReasoningDelta("Check.".into()));
        Ok(Response {
            items: vec![
                Item::Reasoning {
                    text: "[Reasoning redacted]".into(),
                    opaque: None,
                },
                Item::Reasoning {
                    text: "Plan.".into(),
                    opaque: None,
                },
                Item::assistant("Writing."),
                Item::Reasoning {
                    text: "Check.".into(),
                    opaque: None,
                },
                Item::assistant("Done."),
            ],
            usage: Default::default(),
            ttft: None,
        })
    }
}

#[tokio::test(start_paused = true)]
async fn each_reasoning_items_time_reaches_the_journal_and_the_usage_event() {
    let mut agent = agent(Script::new(vec![]));
    agent.switch_provider(Arc::new(Thinks)).unwrap();
    let (tx, mut rx) = crate::event::channel();
    agent.run("think", &tx).await.unwrap();
    drop(tx);
    let expected = vec![
        None,
        Some(Duration::from_millis(300)),
        Some(Duration::from_millis(400)),
    ];
    let mut shown = Vec::new();
    while let Some(event) = rx.recv().await {
        if let Event::Usage { thinking, .. } = event {
            shown.push(thinking);
        }
    }
    assert_eq!(shown, std::slice::from_ref(&expected));
    let journaled: Vec<_> = agent
        .records()
        .iter()
        .filter_map(|record| match record {
            SessionRecord::Usage(sample) => Some(sample.thinking.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(journaled, [expected]);
}
