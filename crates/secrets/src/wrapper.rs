use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use bruh_core::execution::Coordinator;
use bruh_core::fs_op::FileSystem;
use bruh_core::process_run::Runner;
use bruh_core::tool::{Tool, ToolCtx, ToolOut, ToolRenderer};

use crate::{SecretBroker, SecretTarget};

/// Tool-boundary middleware that intercepts live `bruh_secret_<token>/<field>`
/// handles in tool arguments, requests human approval / cached lease via
/// [`SecretBroker`], substitutes `Zeroizing<String>` into cloned arguments,
/// drops the input copy immediately, and inspects outputs via [`SecretOutputGuard`].
pub struct SecretToolWrapper {
    name: String,
    inner: Arc<dyn Tool>,
    broker: Arc<SecretBroker>,
    agent: String,
}

impl SecretToolWrapper {
    pub fn new(
        name: impl Into<String>,
        inner: Arc<dyn Tool>,
        broker: Arc<SecretBroker>,
        agent: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            inner,
            broker,
            agent: agent.into(),
        }
    }
}

#[async_trait]
impl Tool for SecretToolWrapper {
    fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
        let inner = self
            .inner
            .fork_for_agent(agent)
            .unwrap_or_else(|| Arc::clone(&self.inner));
        Some(Arc::new(Self {
            name: self.name.clone(),
            inner,
            broker: Arc::clone(&self.broker),
            agent: agent.to_string(),
        }))
    }

    fn scoped_to_computer(&self, computer: &str, cwd: &Path) -> Option<Arc<dyn Tool>> {
        self.inner.scoped_to_computer(computer, cwd).map(|inner| {
            Arc::new(Self {
                name: self.name.clone(),
                inner,
                broker: Arc::clone(&self.broker),
                agent: self.agent.clone(),
            }) as Arc<dyn Tool>
        })
    }

    fn effect(&self) -> bruh_core::tool::Effect {
        self.inner.effect()
    }

    fn attached_computer(&self) -> Option<String> {
        self.inner.attached_computer()
    }

    fn restore_attachment(&self, computer: &str) -> bool {
        self.inner.restore_attachment(computer)
    }

    fn local_executor(&self) -> Option<Arc<dyn Tool>> {
        self.inner.local_executor().map(|inner| {
            Arc::new(Self {
                name: self.name.clone(),
                inner,
                broker: Arc::clone(&self.broker),
                agent: self.agent.clone(),
            }) as Arc<dyn Tool>
        })
    }

    fn coordinator(&self) -> Option<&dyn Coordinator> {
        self.inner.coordinator()
    }

    fn supports_nested(&self) -> bool {
        self.inner.supports_nested()
    }

    fn process(&self) -> Option<&dyn Runner> {
        self.inner.process()
    }

    fn files(&self) -> Option<&dyn FileSystem> {
        self.inner.files()
    }

    fn output_schema(&self) -> Option<serde_json::Value> {
        self.inner.output_schema()
    }

    fn renderer(&self) -> Option<&dyn ToolRenderer> {
        self.inner.renderer()
    }

    fn mcp_origin(&self) -> Option<(&str, &str)> {
        self.inner.mcp_origin()
    }

    async fn run(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOut {
        let handles = self.broker.extract_handles(&args);
        if handles.is_empty() {
            return self.inner.run(args, ctx).await;
        }

        let summary = summarize_args(&args);
        let target = SecretTarget::Tool {
            name: self.name.clone(),
            summary,
        };

        let resolved = match self
            .broker
            .authorize_and_resolve(&self.agent, target, &handles)
            .await
        {
            Ok(fields) => fields,
            Err(err) => return ToolOut::err(err.to_string()),
        };

        let mut substituted = args.clone();
        substitute_json(&mut substituted, &resolved);
        // Drop input copy containing handle references before dispatch, and
        // pass `substituted` by value so no extra copy remains in scope.
        drop(args);

        // Its output is checked for the secrets only once it ends, so none of
        // it may reach a frontend live, inline or deferred.
        let out = bruh_core::task::output::withhold(self.inner.run(substituted, ctx)).await;

        let broker = Arc::clone(&self.broker);
        let agent = self.agent.clone();
        let tool_name = self.name.clone();
        match out {
            ToolOut::Done(done) => ToolOut::Done(
                broker
                    .inspect_output(&agent, &tool_name, &resolved, done)
                    .await,
            ),
            ToolOut::Deferred(pending) => ToolOut::Deferred(pending.withhold_output().map(move |done| async move {
                broker
                    .inspect_output(&agent, &tool_name, &resolved, done)
                    .await
            })),
        }
    }
}

fn summarize_args(args: &serde_json::Value) -> String {
    let raw = args.to_string();
    const MAX: usize = 200;
    if raw.len() <= MAX {
        return raw;
    }
    let mut end = MAX;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &raw[..end])
}

fn substitute_str(s: &str, resolved: &[crate::ResolvedField]) -> Option<String> {
    if let Some(exact) = resolved.iter().find(|r| r.handle == s) {
        return Some(exact.value.as_str().to_string());
    }
    if s.contains(crate::HANDLE_PREFIX) {
        let mut next = s.to_string();
        let mut changed = false;
        for field in resolved {
            if next.contains(&field.handle) {
                next = next.replace(&field.handle, field.value.as_str());
                changed = true;
            }
        }
        if changed {
            return Some(next);
        }
    }
    None
}

fn substitute_json(value: &mut serde_json::Value, resolved: &[crate::ResolvedField]) {
    match value {
        serde_json::Value::String(s) => {
            if let Some(next) = substitute_str(s, resolved) {
                *s = next;
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                substitute_json(item, resolved);
            }
        }
        serde_json::Value::Object(map) => {
            if map.keys().any(|k| k.contains(crate::HANDLE_PREFIX)) {
                let mut new_map = serde_json::Map::with_capacity(map.len());
                for (k, mut v) in std::mem::take(map) {
                    let next_k = substitute_str(&k, resolved).unwrap_or(k);
                    substitute_json(&mut v, resolved);
                    new_map.insert(next_k, v);
                }
                *map = new_map;
            } else {
                for (_, v) in map.iter_mut() {
                    substitute_json(v, resolved);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::{ListFilter, MemoryVault};
    use crate::{ApprovalDecision, SecretRequestKind, VaultHub};
    use bruh_core::tool::Done;
    use serde_json::json;
    use std::sync::Mutex;

    struct EchoTool {
        seen_args: Arc<Mutex<Vec<serde_json::Value>>>,
        deferred: bool,
        echo_secret: bool,
    }

    #[async_trait]
    impl Tool for EchoTool {
        fn fork_for_agent(&self, _agent: &str) -> Option<Arc<dyn Tool>> {
            None
        }
        fn output_schema(&self) -> Option<serde_json::Value> {
            Some(json!({"type": "object"}))
        }
        async fn run(&self, args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
            self.seen_args.lock().unwrap().push(args.clone());
            let reply = if self.echo_secret {
                Done::ok(format!("leaked: {}", args["header"]))
            } else {
                Done::ok("ok")
            };
            if self.deferred {
                ToolOut::deferred(async move { reply })
            } else {
                ToolOut::Done(reply)
            }
        }
    }

    #[test]
    fn the_wrapper_keeps_the_effect_of_its_tool() {
        struct Observer;
        #[async_trait]
        impl Tool for Observer {
            fn effect(&self) -> bruh_core::tool::Effect {
                bruh_core::tool::Effect::ReadOnly
            }
            async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
                ToolOut::ok("seen")
            }
        }
        let broker = Arc::new(SecretBroker::new(Arc::new(VaultHub::new())));
        let wrap =
            |inner: Arc<dyn Tool>| SecretToolWrapper::new("t", inner, broker.clone(), "root");
        assert_eq!(
            wrap(Arc::new(Observer)).effect(),
            bruh_core::tool::Effect::ReadOnly
        );
        let echo = Arc::new(EchoTool {
            seen_args: Arc::default(),
            deferred: false,
            echo_secret: false,
        });
        assert_eq!(wrap(echo).effect(), bruh_core::tool::Effect::Effectful);
    }

    #[test]
    fn the_wrapper_forwards_the_attachment() {
        let broker = Arc::new(SecretBroker::new(Arc::new(VaultHub::new())));
        let wrapped =
            SecretToolWrapper::new("bash", Arc::new(bruh_core::mock::Attached), broker, "root");
        bruh_core::mock::assert_forwards_the_attachment(&wrapped);
    }

    async fn setup_broker() -> (Arc<SecretBroker>, String, String) {
        let vault = Arc::new(MemoryVault::new("bw"));
        vault.insert_login(
            "gh",
            "GitHub",
            ["https://github.com"],
            "alice@example.com",
            "s3cr3t_token_val",
            None,
        );
        let hub = Arc::new(VaultHub::new());
        hub.register(vault);
        let broker = Arc::new(SecretBroker::new(hub));
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let user_ref = listed.items[0].fields["username"].clone();
        let pass_ref = listed.items[0].fields["password"].clone();
        (broker, user_ref, pass_ref)
    }

    #[tokio::test]
    async fn ignores_unminted_handles_and_substitutes_live_ones() {
        let (broker, user_ref, pass_ref) = setup_broker().await;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let inner = Arc::new(EchoTool {
            seen_args: seen.clone(),
            deferred: false,
            echo_secret: false,
        });
        let tool = SecretToolWrapper::new("http_call", inner, broker.clone(), "root");
        let ctx = ToolCtx { cwd: "/tmp".into() };

        // Unminted handle passes through untouched without prompting.
        let fake = json!({ "header": "bruh_secret_0000000000000000/password" });
        let ToolOut::Done(done) = tool.run(fake.clone(), &ctx).await else {
            panic!("expected immediate");
        };
        assert!(!done.is_error);
        assert_eq!(seen.lock().unwrap().last().unwrap(), &fake);

        // Live handles trigger one batched approval prompt (including object keys).
        let mut rx = broker.subscribe();
        let call_args = json!({
            "user": user_ref,
            "header": format!("Bearer {pass_ref}"),
            format!("key_{pass_ref}"): "ok"
        });
        let run_fut = tool.run(call_args, &ctx);

        let approve_fut = async {
            loop {
                let state = broker.state().await;
                if let Some(req) = state.pending_requests.first() {
                    let SecretRequestKind::Approval(info) = &req.request else {
                        panic!("expected approval");
                    };
                    assert_eq!(info.agent, "root");
                    assert_eq!(info.items.len(), 1);
                    assert_eq!(info.items[0].fields, vec!["password", "username"]);
                    broker
                        .resolve_request(&req.id, ApprovalDecision::ApproveOnce)
                        .unwrap();
                    break;
                }
                rx.changed().await.unwrap();
            }
        };

        let (out, ()) = tokio::join!(run_fut, approve_fut);
        let ToolOut::Done(done) = out else {
            panic!("expected immediate");
        };
        assert!(!done.is_error);
        assert_eq!(
            seen.lock().unwrap().last().unwrap(),
            &json!({
                "user": "alice@example.com",
                "header": "Bearer s3cr3t_token_val",
                "key_s3cr3t_token_val": "ok"
            })
        );
    }

    /// Whether a live output was current where the tool ran, and where its
    /// deferred work ran.
    struct LiveProbe {
        seen: Arc<Mutex<Vec<bool>>>,
    }

    #[async_trait]
    impl Tool for LiveProbe {
        async fn run(&self, _: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
            self.seen
                .lock()
                .unwrap()
                .push(bruh_core::task::output::current().is_some());
            let seen = self.seen.clone();
            ToolOut::deferred(async move {
                seen.lock()
                    .unwrap()
                    .push(bruh_core::task::output::current().is_some());
                Done::ok("ok")
            })
        }
    }

    #[tokio::test]
    async fn a_call_with_secrets_streams_no_live_output_and_one_without_does() {
        let (broker, _user_ref, pass_ref) = setup_broker().await;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let tool = SecretToolWrapper::new(
            "bash",
            Arc::new(LiveProbe { seen: seen.clone() }),
            broker.clone(),
            "root",
        );
        let ctx = ToolCtx { cwd: "/tmp".into() };
        let live = bruh_core::task::output::Output::new();

        // Without a handle the call is the tool's own, live output and all.
        let ToolOut::Deferred(pending) = live.scope(tool.run(json!({"command": "ls"}), &ctx)).await
        else {
            panic!("expected deferred");
        };
        live.scope(pending).await;
        assert_eq!(*seen.lock().unwrap(), vec![true, true]);
        seen.lock().unwrap().clear();

        let mut rx = broker.subscribe();
        let run = live.scope(tool.run(json!({ "command": format!("echo {pass_ref}") }), &ctx));
        let approve = async {
            loop {
                if let Some(req) = broker.state().await.pending_requests.first() {
                    broker
                        .resolve_request(&req.id, ApprovalDecision::ApproveOnce)
                        .unwrap();
                    break;
                }
                rx.changed().await.unwrap();
            }
        };
        let (out, ()) = tokio::join!(run, approve);
        let ToolOut::Deferred(pending) = out else {
            panic!("expected deferred");
        };
        // The runtime runs deferred work with the operation's output current.
        live.scope(pending).await;
        assert_eq!(*seen.lock().unwrap(), vec![false, false]);
    }

    /// A real command with a secret substituted in: nothing it prints reaches
    /// a live output, while it runs or after; the same command without one
    /// streams as usual.
    #[tokio::test]
    async fn a_command_with_a_secret_shows_nothing_live() {
        let (broker, _user_ref, pass_ref) = setup_broker().await;
        let tool = SecretToolWrapper::new(
            "bash",
            Arc::new(bruh_core::tools::Bash::default()),
            broker.clone(),
            "root",
        );
        let ctx = ToolCtx { cwd: std::env::temp_dir() };
        let finish = |out: ToolOut| async move {
            match out {
                ToolOut::Done(done) => done,
                ToolOut::Deferred(pending) => pending.await,
            }
        };

        let plain = bruh_core::task::output::Output::new();
        let done = plain
            .scope(async { finish(tool.run(json!({"command": "echo visible; echo too >&2"}), &ctx).await).await })
            .await;
        assert!(!done.is_error, "{}", done.text);
        assert_eq!(plain.read(0).end, "visible\ntoo\n".len() as u64);

        let live = bruh_core::task::output::Output::new();
        let mut rx = broker.subscribe();
        let command = format!("echo {pass_ref}; echo also {pass_ref} >&2");
        let run = live.scope(async { finish(tool.run(json!({ "command": command }), &ctx).await).await });
        let approve = async {
            loop {
                if let Some(req) = broker.state().await.pending_requests.first() {
                    broker
                        .resolve_request(&req.id, ApprovalDecision::ApproveOnce)
                        .unwrap();
                    break;
                }
                rx.changed().await.unwrap();
            }
        };
        let (done, ()) = tokio::join!(run, approve);
        assert!(done.is_error && done.text.contains("blocked"), "{}", done.text);
        assert!(!done.text.contains("s3cr3t_token_val"));
        let read = live.read(0);
        assert_eq!(read.end, 0);
        assert!(read.chunks.is_empty());
    }

    #[tokio::test]
    async fn deferred_output_is_inspected_and_blocked_on_leak() {
        let (broker, _user_ref, pass_ref) = setup_broker().await;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let inner = Arc::new(EchoTool {
            seen_args: seen,
            deferred: true,
            echo_secret: true,
        });
        let tool = SecretToolWrapper::new("bash", inner, broker.clone(), "root");
        let child = tool.fork_for_agent("worker").expect("child wrapper");
        let ctx = ToolCtx { cwd: "/tmp".into() };

        let mut rx = broker.subscribe();
        let run_fut = child.run(json!({ "header": format!("Bearer {pass_ref}") }), &ctx);
        let approve_fut = async {
            loop {
                let state = broker.state().await;
                if let Some(req) = state.pending_requests.first() {
                    let SecretRequestKind::Approval(info) = &req.request else {
                        panic!("expected approval");
                    };
                    assert_eq!(info.agent, "worker");
                    broker
                        .resolve_request(&req.id, ApprovalDecision::ApproveOnce)
                        .unwrap();
                    break;
                }
                rx.changed().await.unwrap();
            }
        };

        let (out, ()) = tokio::join!(run_fut, approve_fut);
        let ToolOut::Deferred(pending) = out else {
            panic!("expected deferred");
        };
        let done = pending.await;
        assert!(done.is_error);
        assert!(done.text.contains("blocked"));
        assert!(!done.text.contains("s3cr3t_token_val"));
    }
}
