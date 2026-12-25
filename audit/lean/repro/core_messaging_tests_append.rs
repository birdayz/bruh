// ---- lean-audit throwaway reproduction (not part of the repo) ----

/// Admits a session note into the agent's own inbox while the request that
/// answers a session request is in flight, then says nothing to the note.
struct NoteDuringFirst {
    inbox: Mutex<Option<Inbox>>,
    observed: Arc<Observed>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl Provider for NoteDuringFirst {
    fn name(&self) -> &str {
        "script"
    }

    fn default_model(&self) -> &str {
        "test"
    }

    async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
        match self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 => {
                let inbox = self.inbox.lock().unwrap().clone().expect("inbox installed");
                inbox
                    .recipient()
                    .admit(envelope("note", Kind::Note), self.observed.clone())
                    .unwrap();
                Ok(Response {
                    items: vec![Item::assistant("the final answer")],
                    usage: Usage::default(),
                    ttft: None,
                })
            }
            _ => Err(crate::provider::ResponseFailure::silent(
                "completed without usable output",
                Usage::default(),
                None,
            )
            .into()),
        }
    }
}

#[tokio::test]
async fn repro_finding2_silent_step_after_a_joined_note_erases_a_session_requests_answer() {
    let observed = Arc::new(Observed::default());
    let provider = Arc::new(NoteDuringFirst {
        inbox: Mutex::new(None),
        observed: observed.clone(),
        calls: Default::default(),
    });
    let mut agent = Agent::new(provider.clone(), Registry::new(), ToolCtx { cwd: "/".into() });
    *provider.inbox.lock().unwrap() = Some(agent.inbox());
    admit(&agent, "req", Kind::Request, &observed);
    let (tx, mut rx) = crate::event::channel();
    let ran = agent.run_pending(&tx).await;
    *provider.inbox.lock().unwrap() = None;
    let final_responses: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|event| match event {
            crate::Event::FinalResponse { text } => Some(text),
            _ => None,
        })
        .collect();
    let outcomes = observed.outcomes.lock().unwrap().clone();
    eprintln!("REPRO2-core run_pending={ran:?}");
    eprintln!("REPRO2-core final responses={final_responses:?}");
    eprintln!("REPRO2-core history={:?}", agent.items());
    eprintln!("REPRO2-core outcomes={outcomes:?}");
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, OutcomeStatus::Completed);
    assert_eq!(
        outcomes[0].text, "the final answer",
        "the request's answer is the final assistant message of the turn that consumed it"
    );
}
