use super::*;

/// Where agents run, as a test says.
#[derive(Default)]
struct Targets(Mutex<HashMap<String, pb::ExecutionTarget>>);
impl crate::Computers for Targets {
    fn targets(&self) -> HashMap<String, pb::ExecutionTarget> {
        self.0.lock().unwrap().clone()
    }
    fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        tokio::sync::watch::Sender::new(0).subscribe()
    }
}

fn published(update: &pb::WatchResponse) -> (&str, Option<&pb::ExecutionTarget>) {
    let Some(Update::Agent(update)) = &update.update else {
        panic!("an agent's update: {update:?}");
    };
    let Some(Change::Status(status)) = &update.change else {
        panic!("a status: {update:?}");
    };
    (update.agent.as_str(), status.execution.as_option())
}

#[tokio::test]
async fn the_root_is_republished_when_it_moves_and_only_then() {
    let directory = tempfile::tempdir().unwrap();
    let targets = Arc::new(Targets::default());
    let mut conversation = Arc::try_unwrap(super::retry_tests::conversation(directory.path()))
        .ok()
        .unwrap();
    conversation.computers = Some(targets.clone());
    let conversation = Arc::new(conversation);
    let (_, mut changes) = conversation.watch();

    // On `local` there is nothing to say.
    conversation.refresh_execution();
    assert!(changes.try_recv().is_err());

    let devbox = pb::ExecutionTarget {
        computer: "devbox".into(),
        endpoint: "sandbox_host devbox".into(),
        cwd: "/workspace".into(),
        connection: pb::execution_target::Connection::CONNECTION_CONNECTED.into(),
        ..Default::default()
    };
    targets
        .0
        .lock()
        .unwrap()
        .insert(bruh_agents::ROOT.into(), devbox.clone());
    conversation.refresh_execution();
    let update = changes.try_recv().unwrap();
    assert_eq!(published(&update), (bruh_agents::ROOT, Some(&devbox)));
    // A change elsewhere in the catalog does not republish it.
    conversation.refresh_execution();
    assert!(changes.try_recv().is_err());
    let (snapshot, _) = conversation.watch();
    assert_eq!(
        snapshot.agents[0]
            .status
            .as_option()
            .unwrap()
            .execution
            .as_option(),
        Some(&devbox)
    );

    let disconnected = pb::ExecutionTarget {
        connection: pb::execution_target::Connection::CONNECTION_DISCONNECTED.into(),
        ..devbox
    };
    targets
        .0
        .lock()
        .unwrap()
        .insert(bruh_agents::ROOT.into(), disconnected.clone());
    conversation.refresh_execution();
    let update = changes.try_recv().unwrap();
    assert_eq!(published(&update), (bruh_agents::ROOT, Some(&disconnected)));

    targets.0.lock().unwrap().clear();
    conversation.refresh_execution();
    let update = changes.try_recv().unwrap();
    assert_eq!(published(&update), (bruh_agents::ROOT, None));
}
