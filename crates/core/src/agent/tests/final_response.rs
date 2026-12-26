use super::*;

struct Classified {
    script: Arc<Script>,
    models: Mutex<Vec<String>>,
}

#[async_trait]
impl Provider for Classified {
    fn name(&self) -> &str {
        "classified"
    }

    fn default_model(&self) -> &str {
        "creation-model"
    }

    fn is_final_message(&self, model: &str, item: &Item) -> bool {
        self.models.lock().unwrap().push(model.to_owned());
        matches!(item, Item::Message { role: Role::Assistant, text, .. }
            if !text.starts_with("commentary:"))
    }

    async fn stream(&self, request: Request<'_>, tx: &EventTx) -> Result<Response> {
        self.script.stream(request, tx).await
    }
}

fn classified_agent(provider: Arc<Classified>) -> Agent {
    let mut agent = agent(Script::new(vec![]));
    agent.switch_provider(provider).unwrap();
    agent.switch_model("effective-model").unwrap();
    agent
}

fn response(items: Vec<Item>) -> Vec<SessionRecord> {
    items
        .into_iter()
        .map(SessionRecord::Item)
        .chain([SessionRecord::Usage(Usage::default().into())])
        .collect()
}

#[test]
fn default_classification_recovers_exact_committed_assistant_text() {
    let mut agent = agent(Script::new(vec![]));
    let text = "  The answer.\nSecond line.\n";
    agent
        .resume(response(vec![
            Item::user("question"),
            Item::assistant(text),
        ]))
        .unwrap();
    assert_eq!(agent.last_final_response(), Some(text));
}

#[test]
fn recovery_uses_committed_response_spans_not_projection_or_partial_work() {
    let provider = Arc::new(Classified {
        script: Script::new(vec![]),
        models: Mutex::new(vec![]),
    });
    let cases = [
        (
            "commentary",
            response(vec![Item::assistant("commentary: not an answer")]),
        ),
        (
            "last classified empty",
            response(vec![Item::assistant("superseded"), Item::assistant("")]),
        ),
        (
            "last classified blank",
            response(vec![
                Item::assistant("superseded"),
                Item::assistant(" \t\n"),
            ]),
        ),
        (
            "tool-calling final",
            response(vec![Item::assistant("premature"), call("c", "ping", "{}")]),
        ),
        (
            "measured failed attempt",
            vec![SessionRecord::Usage(Usage::default().into())],
        ),
        (
            "uncommitted tail",
            vec![
                SessionRecord::Item(Item::assistant("unfinished")),
                SessionRecord::AuxiliaryUsage(Usage::default().into()),
            ],
        ),
        (
            "compacted answer",
            vec![
                SessionRecord::Compacted(vec![Item::assistant("projected answer")]),
                SessionRecord::Usage(Usage::default().into()),
            ],
        ),
    ];
    for (name, tail) in cases {
        for prior in [None, Some("previous answer")] {
            let mut records = prior
                .map(|text| response(vec![Item::user("first"), Item::assistant(text)]))
                .unwrap_or_default();
            records.push(SessionRecord::Item(Item::user("next")));
            records.extend(tail.clone());
            let mut agent = classified_agent(provider.clone());
            agent.resume(records).unwrap();
            assert_eq!(agent.last_final_response(), prior, "{name}, {prior:?}");
        }
    }
    let models = provider.models.lock().unwrap();
    assert!(!models.is_empty());
    assert!(models.iter().all(|model| model == "effective-model"));
}

#[tokio::test]
async fn recovery_and_live_candidates_share_final_text_selection() {
    let cases = [
        (
            "trailing commentary",
            vec![vec![
                Item::assistant("  current answer\n"),
                Item::assistant("commentary: trailing"),
            ]],
            Some("  current answer\n"),
            "  current answer\n",
        ),
        (
            "commentary only",
            vec![vec![Item::assistant("commentary: not an answer")]],
            None,
            "previous answer",
        ),
        (
            "last classified empty",
            vec![vec![Item::assistant("superseded"), Item::assistant("")]],
            Some(""),
            "previous answer",
        ),
        (
            "last classified blank",
            vec![vec![
                Item::assistant("superseded"),
                Item::assistant(" \t\n"),
            ]],
            Some(" \t\n"),
            "previous answer",
        ),
        (
            "tool final then commentary",
            vec![
                vec![Item::assistant("premature"), call("c", "ping", "{}")],
                vec![Item::assistant("commentary: terminal")],
            ],
            None,
            "previous answer",
        ),
    ];
    for (name, steps, candidate, recovered) in cases {
        let provider = Arc::new(Classified {
            script: Script::new(
                [vec![Item::assistant("previous answer")]]
                    .into_iter()
                    .chain(steps)
                    .collect(),
            ),
            models: Mutex::new(vec![]),
        });
        let mut agent = classified_agent(provider.clone());
        agent
            .run("first", &crate::event::channel().0)
            .await
            .unwrap();
        let (tx, rx) = crate::event::channel();
        agent.run("next", &tx).await.unwrap();
        let events = drain(rx);
        let final_text = events.iter().rev().find_map(|event| match event {
            Event::FinalResponse { text } => Some(text.as_deref()),
            _ => None,
        });
        assert_eq!(final_text, Some(candidate), "{name}");
        assert_eq!(agent.last_final_response(), Some(recovered), "{name}");
        let mut restored = classified_agent(provider.clone());
        restored.resume(agent.records().to_vec()).unwrap();
        assert_eq!(restored.last_final_response(), Some(recovered), "{name}");
        let models = provider.models.lock().unwrap();
        assert!(!models.is_empty());
        assert!(models.iter().all(|model| model == "effective-model"));
    }
}

#[tokio::test]
async fn failed_continuation_does_not_recover_a_tool_response_as_a_final() {
    let provider = Arc::new(Classified {
        script: Script::new(vec![
            vec![Item::assistant("previous answer")],
            vec![Item::assistant("premature"), call("c", "ping", "{}")],
        ]),
        models: Mutex::new(vec![]),
    });
    let mut agent = classified_agent(provider.clone());
    let (tx, _rx) = crate::event::channel();
    agent.run("first", &tx).await.unwrap();
    assert!(agent.run("next", &tx).await.is_err());
    assert_eq!(agent.last_final_response(), Some("previous answer"));
    let mut restored = classified_agent(provider);
    restored.resume(agent.records().to_vec()).unwrap();
    assert_eq!(restored.last_final_response(), Some("previous answer"));
}

#[tokio::test]
async fn measured_failure_does_not_replace_the_previous_final_response() {
    let mut agent = agent(Script::new(vec![vec![Item::assistant("previous answer")]]));
    let (tx, _rx) = crate::event::channel();
    agent.run("first", &tx).await.unwrap();
    agent
        .switch_provider(Arc::new(MeasuredFailureProvider { wrapped: false }))
        .unwrap();
    assert!(agent.run("next", &tx).await.is_err());
    assert!(matches!(
        agent
            .records()
            .iter()
            .rev()
            .find(|record| !matches!(record, SessionRecord::Durable(_))),
        Some(SessionRecord::Usage(_))
    ));
    assert_eq!(agent.last_final_response(), Some("previous answer"));
}
