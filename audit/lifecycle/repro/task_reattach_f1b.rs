
// ---- audit-lifecycle throwaway reproduction (not part of bruh) ----

/// A foreground tool that never ends: a server, a watcher.
struct Serve;

#[async_trait]
impl Tool for Serve {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        ToolOut::foreground(std::future::pending())
    }
}

/// A foreground tool that ends at once.
struct Ping;

#[async_trait]
impl Tool for Ping {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        ToolOut::foreground(async { Done::ok("pong") })
    }
}

/// A coordinator (as `script` is) that awaits one nested foreground call.
struct Awaits(&'static str);

#[async_trait]
impl crate::execution::Coordinator for Awaits {
    async fn execute(
        &self,
        _args: serde_json::Value,
        host: Arc<dyn crate::execution::Host>,
    ) -> Result<serde_json::Value, String> {
        host.call(self.0, serde_json::json!({})).await
    }
}

#[async_trait]
impl Tool for Awaits {
    fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
        Some(self)
    }
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        unreachable!("a coordinator runs through its host")
    }
}

/// `scripts` background scripts, each awaiting a nested foreground command
/// that does not end; then one more foreground call, direct or nested in a
/// script. Whether that call's turn finished within two seconds, and how many
/// of the scripts are listed as background tasks.
async fn audit_f1b_run(scripts: usize, nested: bool) -> (bool, usize) {
    let session = Session::new();
    let services: Vec<Item> = (0..scripts)
        .map(|i| call(&format!("s{i}"), "svc", r#"{"background":true}"#))
        .collect();
    let probe = if nested {
        call("p", "probe", "{}")
    } else {
        call("p", "ping", "{}")
    };
    let steps = vec![
        services,
        vec![Item::assistant("started")],
        vec![probe],
        vec![Item::assistant("answered")],
    ];
    let (mut agent, _provider) = session.agent(steps);
    let registry = agent.tool_registry();
    registry
        .register(Arc::new(Serve), definition("serve", Async::Never))
        .unwrap();
    registry
        .register(Arc::new(Ping), definition("ping", Async::Never))
        .unwrap();
    registry
        .register(Arc::new(Awaits("serve")), definition("svc", Async::Sometimes))
        .unwrap();
    registry
        .register(Arc::new(Awaits("ping")), definition("probe", Async::Never))
        .unwrap();
    let (tx, _rx) = crate::event::channel();
    agent.run("start the services", &tx).await.unwrap();
    eventually("the scripts never became background tasks", || {
        agent.tasks().listing().iter().filter(|t| t.tool == "svc").count() == scripts
    })
    .await;
    // Let each script make its nested call.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let background = agent
        .tasks()
        .listing()
        .iter()
        .filter(|t| t.tool == "svc")
        .count();
    let finished = match tokio::time::timeout(Duration::from_secs(2), agent.run("is it up?", &tx)).await {
        Ok(turn) => {
            turn.expect("the turn ended with an error, which is not what is measured here");
            true
        }
        Err(_) => false,
    };
    (finished, background)
}

/// After #122: a script that was handed off, or started in the background, is
/// a background task, yet the command it awaits is a nested *foreground* call
/// (`execution.rs`, `call_with_details`: `spawn_foreground` + `wait_result`,
/// never promoted). It keeps a foreground permit for as long as it runs.
#[tokio::test]
async fn audit_f1b_background_scripts_awaiting_nested_commands_starve_foreground_calls() {
    let max = crate::task::MAX_RUNNING;
    for nested in [false, true] {
        let kind = if nested { "nested in a script" } else { "direct" };
        let (finished, background) = audit_f1b_run(max - 1, nested).await;
        eprintln!(
            "AUDIT-F1B {} background scripts each awaiting a command that does not end (listed as background tasks: {background}); a foreground call, {kind}: finished within 2s: {finished}",
            max - 1
        );
        assert!(finished, "seven leave one foreground permit");
        let (finished, background) = audit_f1b_run(max, nested).await;
        eprintln!(
            "AUDIT-F1B {max} background scripts each awaiting a command that does not end (listed as background tasks: {background}); a foreground call, {kind}: finished within 2s: {finished}"
        );
        assert!(
            !finished,
            "eight background scripts hold every foreground permit through their nested calls"
        );
    }
}
