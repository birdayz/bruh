use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bruh_config::McpServer;
#[cfg(test)]
use bruh_config::StdioMcpServer;
use bruh_core::process::{Group, Scope};
use bruh_core::tool::{Async, Concurrency, Done, Effect};
use bruh_core::{Tool, ToolCtx, ToolDef, ToolOut, ToolSet};
use rmcp::{
    RoleClient, ServiceExt,
    model::CallToolRequestParams,
    service::{RunningService, RunningServiceCancellationToken, ServiceError},
};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, ReadBuf};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, watch};

use crate::{Cancellation, ConnectError, Connected, Connection, Connector};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_LINE: usize = 8 * 1024 * 1024;
const MAX_TOOLS: usize = 2_000;

/// Official SDK MCP-over-stdio connector with owned subprocess cleanup.
///
/// MCP tools are conservatively `Exclusive`; the SDK owns the protocol reader.
#[derive(Debug, Clone, Default)]
pub struct StdioConnector;

impl StdioConnector {
    pub fn with_elicitation(
        self,
        router: Arc<crate::elicitation::ElicitationRouter>,
    ) -> StdioElicitingConnector {
        StdioElicitingConnector { router }
    }
}

#[derive(Clone)]
pub struct StdioElicitingConnector {
    router: Arc<crate::elicitation::ElicitationRouter>,
}

#[async_trait]
impl Connector for StdioElicitingConnector {
    async fn connect(
        &self,
        id: &str,
        config: &McpServer,
        _generation: u64,
        cancellation: Cancellation,
    ) -> Result<Connected, ConnectError> {
        connect(id, config, cancellation, Some(Arc::clone(&self.router))).await
    }
}

#[async_trait]
impl Connector for StdioConnector {
    async fn connect(
        &self,
        id: &str,
        config: &McpServer,
        _generation: u64,
        cancellation: Cancellation,
    ) -> Result<Connected, ConnectError> {
        connect(id, config, cancellation, crate::elicitation::current()).await
    }
}

pub(crate) async fn connect_with_elicitation(
    id: &str,
    config: &McpServer,
    cancellation: Cancellation,
    elicitation: Option<Arc<crate::elicitation::ElicitationRouter>>,
) -> Result<Connected, ConnectError> {
    connect(id, config, cancellation, elicitation).await
}

async fn connect(
    id: &str,
    config: &McpServer,
    mut cancellation: Cancellation,
    elicitation: Option<Arc<crate::elicitation::ElicitationRouter>>,
) -> Result<Connected, ConnectError> {
    let config = config
        .stdio
        .as_ref()
        .ok_or_else(|| ConnectError::new("not a stdio MCP server"))?;
    let mut command = Command::new(&config.command);
    command.args(&config.args);
    bruh_secrets::strip_vault_env(&mut command);
    command
        .envs(&config.env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(cwd) = &config.cwd {
        command.current_dir(cwd);
    }
    // Its own process group, owned like every other (in the root scope, so a
    // shutdown and the crash reaper reach it too). A server that runs out of
    // memory is the OOM killer's choice, not bruh.
    bruh_core::process::isolate(&mut command);
    let mut child = tokio::task::spawn_blocking(move || command.spawn())
        .await
        .map_err(|error| ConnectError::new(format!("MCP process launcher stopped: {error}")))?
        .map_err(|error| ConnectError::new(format!("could not start MCP server: {error}")))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| ConnectError::new("MCP server has no stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ConnectError::new("MCP server has no stdout"))?;
    let stderr = child.stderr.take().map(|mut stderr| {
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        })
    });
    let group = Group::adopt_in(child.id(), &Scope::root());
    #[cfg(unix)]
    let process_group = group.pgid();
    let child_pid = child.id();

    let mut session = Session {
        child,
        stderr,
        service: None,
        group: Some(group),
    };
    let refresh = crate::catalog::Refresh::default();
    let (handler, mut changed) = match &elicitation {
        Some(router) => {
            crate::catalog::Handler::with_elicitation(id.to_string(), Arc::clone(router))
        }
        None => crate::catalog::Handler::new(),
    };
    let setup = tokio::select! {
        _ = cancellation.cancelled() => {
            refresh.close().await;
            session.terminate().await;
            return Err(ConnectError::new("MCP initialization cancelled"));
        }
        setup = tokio::time::timeout(CONNECT_TIMEOUT, async {
            session.service = Some(handler.serve((LimitedLines { inner: stdout, line: 0 }, stdin)).await
                .map_err(|_| ConnectError::new("MCP stdio initialization failed"))?);
            let peer = session.service.as_ref().unwrap().peer();
            crate::catalog::uncached(peer).await;
            refresh.listen(peer, &mut changed, None).await?;
            let definitions = crate::http::list(id, peer).await?;
            changed.check()?;
            Ok::<_, ConnectError>(definitions)
        }) => setup,
    };
    let definitions = match setup {
        Ok(Ok(definitions)) => definitions,
        Ok(Err(error)) => {
            refresh.close().await;
            session.terminate().await;
            return Err(error);
        }
        Err(_) => {
            refresh.close().await;
            session.terminate().await;
            return Err(ConnectError::new("MCP initialization timed out"));
        }
    };
    let cancel = session.service.as_ref().unwrap().cancellation_token();
    let peer = session.service.as_ref().unwrap().peer().clone();
    let elicitation_guard = elicitation
        .as_ref()
        .map(|router| router.register_peer(id, peer.clone()));
    let (health_tx, health) = watch::channel(None);
    let connection = Arc::new(StdioConnection {
        closed: AtomicBool::new(false),
        session: Mutex::new(Some(session)),
        cancel: std::sync::Mutex::new(Some(cancel)),
        health: health_tx,
        monitor: std::sync::Mutex::new(None),
        refresh,
        publication: crate::PublicationFence::default(),
        elicitation: elicitation_guard,
        #[cfg(unix)]
        process_group: std::sync::atomic::AtomicI32::new(process_group.unwrap_or_default()),
    });
    let weak = Arc::downgrade(&connection);
    let mut exited = exit_watch(child_pid);
    let monitor = tokio::spawn(async move {
        loop {
            // Sleep until the child exits where the OS can say so. Once it has,
            // fall back to the short poll only if pidfd was unavailable or the
            // kernel hasn't finalized waitpid status yet.
            let from_pidfd = match exited.take() {
                Some(exit) => {
                    exit.wait().await;
                    true
                }
                None => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    false
                }
            };
            let Some(connection) = weak.upgrade() else {
                return;
            };
            if connection.closed.load(Ordering::Acquire) {
                return;
            }
            let Ok(mut session) = connection.session.try_lock() else {
                if from_pidfd {
                    // pidfd readiness proves the direct child exited while an
                    // in-flight call holds the session mutex (e.g. a grandchild
                    // kept stdout open). Fence immediately: revoke() signals the
                    // process group to unblock the call, while close() still
                    // owns reaping.
                    connection
                        .health
                        .send_replace(Some("MCP process exited unexpectedly".into()));
                    connection.revoke();
                    return;
                }
                continue;
            };
            let Some(session) = session.as_mut() else {
                return;
            };
            match session.child.try_wait() {
                Ok(Some(status)) => {
                    connection
                        .health
                        .send_replace(Some(format!("MCP process exited unexpectedly ({status})")));
                    connection.revoke();
                    return;
                }
                Ok(None) => {}
                Err(error) => {
                    connection
                        .health
                        .send_replace(Some(format!("failed to inspect MCP process: {error}")));
                    connection.revoke();
                    return;
                }
            }
        }
    });
    *connection.monitor.lock().unwrap() = Some(monitor);
    let ttl = definitions.ttl;
    let tools = connection.tools(definitions.tools.clone());
    let weak = Arc::downgrade(&connection);
    let failed = weak.clone();
    let catalogs = connection.refresh.start(
        id.to_string(),
        peer,
        changed,
        None,
        definitions.tools,
        move |definitions| {
            let connection = weak.upgrade()?;
            (!connection.closed.load(Ordering::Acquire)).then(|| connection.tools(definitions))
        },
        move |error| {
            if let Some(connection) = failed.upgrade() {
                connection.revoke();
                connection.health.send_replace(Some(error.to_string()));
            }
        },
    );
    Ok(Connected::new(tools, connection)
        .with_ttl(ttl)
        .with_health(health)
        .with_catalogs(catalogs))
}

/// Readiness on process exit, without reaping: `terminate` still owns `wait`.
#[cfg(target_os = "linux")]
struct Exit(tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>);

#[cfg(target_os = "linux")]
impl Exit {
    async fn wait(&self) {
        let _ = self.0.readable().await;
    }
}

#[cfg(target_os = "linux")]
fn exit_watch(pid: Option<u32>) -> Option<Exit> {
    use std::os::fd::FromRawFd;
    // SAFETY: pidfd_open takes a pid and flags and returns a new fd or -1.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid? as libc::pid_t, 0) };
    if fd < 0 {
        return None;
    }
    // SAFETY: a fresh descriptor nobody else owns.
    let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) };
    tokio::io::unix::AsyncFd::with_interest(fd, tokio::io::Interest::READABLE)
        .ok()
        .map(Exit)
}

/// Elsewhere there is no exit event to wait on; the monitor polls.
#[cfg(not(target_os = "linux"))]
struct Exit;

#[cfg(not(target_os = "linux"))]
impl Exit {
    async fn wait(&self) {}
}

#[cfg(not(target_os = "linux"))]
fn exit_watch(_: Option<u32>) -> Option<Exit> {
    None
}

#[derive(Clone, PartialEq)]
pub(crate) struct ListedTool {
    pub(crate) remote_name: String,
    pub(crate) def: ToolDef,
    /// The server's `outputSchema`, when core's validator can compile it.
    pub(crate) output_schema: Option<Value>,
    /// What running a call again would do, from the server's annotations.
    pub(crate) effect: Effect,
}

/// The re-run safety a server's tool `annotations` claim. The hints are
/// optional and untrusted, so only an explicit claim relaxes the default:
/// `readOnlyHint: true` is read-only; `idempotentHint: true` with
/// `destructiveHint: false` (which defaults to true) is idempotent; anything
/// else may repeat its effect.
pub(crate) fn annotated_effect(tool: &Value) -> Effect {
    let hint = |name: &str| {
        tool.get("annotations")
            .and_then(|annotations| annotations.get(name))
            .and_then(Value::as_bool)
    };
    if hint("readOnlyHint") == Some(true) {
        Effect::ReadOnly
    } else if hint("idempotentHint") == Some(true) && hint("destructiveHint") == Some(false) {
        Effect::Idempotent
    } else {
        Effect::Effectful
    }
}

pub(crate) fn translate_list_page(
    id: &str,
    result: Value,
) -> Result<(Vec<ListedTool>, Option<String>), ConnectError> {
    let listed = result
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| ConnectError::new("MCP tools/list returned no tools array"))?;
    if listed.len() > MAX_TOOLS {
        return Err(ConnectError::new("MCP tool catalog is too large"));
    }
    let mut out = Vec::with_capacity(listed.len());
    for value in listed {
        let remote_name = value
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| ConnectError::new("MCP tool has no name"))?;
        let visible = format!("{id}.{remote_name}");
        if visible.len() > 128 || !representable(&visible) {
            continue;
        }
        let description = value
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("MCP tool")
            .to_string();
        let parameters = value
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object" }));
        if !parameters.is_object() {
            return Err(ConnectError::new(format!(
                "MCP tool `{visible}` has a non-object inputSchema"
            )));
        }
        // A schema core cannot compile would block every structured result;
        // without it the tool simply makes no promise about its value.
        let output_schema = value
            .get("outputSchema")
            .filter(|schema| schema.is_object())
            .filter(|schema| bruh_core::execution::validation::Validator::new(schema).is_ok())
            .cloned();
        out.push(ListedTool {
            remote_name: remote_name.to_string(),
            output_schema,
            effect: annotated_effect(value),
            def: ToolDef {
                name: visible,
                description,
                parameters,
                asyncness: Async::Never,
                concurrency: Concurrency::Exclusive,
            },
        });
    }
    let cursor = result
        .get("nextCursor")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok((out, cursor))
}

fn representable(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

struct StdioConnection {
    closed: AtomicBool,
    session: Mutex<Option<Session>>,
    cancel: std::sync::Mutex<Option<RunningServiceCancellationToken>>,
    health: watch::Sender<Option<String>>,
    monitor: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    refresh: crate::catalog::Refresh,
    publication: crate::PublicationFence,
    elicitation: Option<crate::elicitation::PeerGuard>,
    #[cfg(unix)]
    process_group: std::sync::atomic::AtomicI32,
}

impl StdioConnection {
    fn tools(self: &Arc<Self>, definitions: Vec<ListedTool>) -> ToolSet {
        let mut tools = ToolSet::new();
        for definition in definitions {
            tools.push(
                Arc::new(RemoteTool {
                    remote_name: definition.remote_name,
                    output_schema: definition.output_schema,
                    effect: definition.effect,
                    connection: self.clone(),
                }),
                definition.def,
            );
        }
        tools
    }

    async fn call(&self, name: &str, arguments: Value) -> Done {
        if self.closed.load(Ordering::Acquire) {
            return Done::err("MCP server was removed or reconfigured");
        }
        let Some(arguments) = arguments.as_object() else {
            return Done::err("MCP arguments must be an object");
        };
        let _ordinary_guard = match &self.elicitation {
            Some(guard) => match guard.begin_ordinary_call() {
                Ok(call_guard) => Some(call_guard),
                Err(msg) => return Done::err(msg),
            },
            None => None,
        };
        let mut session = self.session.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return Done::err("MCP server was removed or reconfigured");
        }
        let Some(session) = session.as_mut() else {
            return Done::err("MCP server is closed");
        };
        let request =
            CallToolRequestParams::new(name.to_string()).with_arguments(arguments.clone());
        let result = match tokio::time::timeout(
            CALL_TIMEOUT,
            session.service.as_ref().unwrap().peer().call_tool(request),
        )
        .await
        {
            Ok(Ok(result)) => match serde_json::to_value(result) {
                Ok(value) => value,
                Err(_) => return Done::err("MCP result conversion failed"),
            },
            Ok(Err(ServiceError::McpError(error))) => return Done::err(error.message.to_string()),
            error => {
                if self.closed.load(Ordering::Acquire) {
                    let message =
                        self.health.borrow().clone().unwrap_or_else(|| {
                            "MCP server was removed or reconfigured".to_string()
                        });
                    return Done::err(message);
                }
                let summary = if error.is_err() {
                    "MCP tool call timed out"
                } else {
                    "MCP stdio call failed"
                }
                .to_string();
                self.revoke();
                self.health.send_replace(Some(summary.clone()));
                return Done::err(summary);
            }
        };
        match tokio::task::spawn_blocking(move || translate_result(result)).await {
            Ok(done) => done,
            Err(error) => Done::err(format!("MCP result translator stopped: {error}")),
        }
    }
}

impl Drop for StdioConnection {
    fn drop(&mut self) {
        if let Ok(monitor) = self.monitor.get_mut()
            && let Some(monitor) = monitor.take()
        {
            monitor.abort();
        }
    }
}

#[async_trait]
impl Connection for StdioConnection {
    fn publication_fence(&self) -> Option<&crate::PublicationFence> {
        Some(&self.publication)
    }

    fn rediscover(&self) -> Option<crate::Rediscovery> {
        self.refresh.rediscover()
    }

    fn revoke(&self) {
        self.publication.revoke();
        self.closed.store(true, Ordering::Release);
        if let Some(guard) = &self.elicitation {
            guard.revoke();
        }
        self.refresh.abort();
        if let Some(cancel) = self.cancel.lock().unwrap().take() {
            cancel.cancel();
        }
        // Interrupt an in-flight read before async cleanup waits for the session
        // mutex. Otherwise removal could inherit the full tool-call timeout.
        #[cfg(unix)]
        {
            let group = self.process_group.load(Ordering::Acquire);
            if group > 0 {
                unsafe {
                    libc::kill(-group, libc::SIGTERM);
                }
            }
        }
    }

    async fn close(&self) {
        self.revoke();
        self.refresh.close().await;
        if let Some(mut session) = self.session.lock().await.take() {
            session.terminate().await;
        }
        let monitor = self.monitor.lock().unwrap().take();
        if let Some(monitor) = monitor {
            let _ = monitor.await;
        }
    }
}

struct RemoteTool {
    remote_name: String,
    output_schema: Option<Value>,
    effect: Effect,
    connection: Arc<StdioConnection>,
}

#[async_trait]
impl Tool for RemoteTool {
    fn effect(&self) -> Effect {
        self.effect
    }

    fn output_schema(&self) -> Option<Value> {
        self.output_schema.clone()
    }

    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOut {
        let done = self.connection.call(&self.remote_name, args).await;
        ToolOut::Done(require_structured(done, self.output_schema.is_some()))
    }
}

/// A tool with an output schema promises structured results (MCP's MUST). A
/// success without one breaks that promise; say so, keeping the server's text
/// for the model, rather than reporting a schema mismatch against the text.
pub(crate) fn require_structured(mut done: Done, declared: bool) -> Done {
    if declared && !done.is_error && done.output_kind != bruh_core::tool::OutputKind::Json {
        let text = std::mem::take(&mut done.text);
        done.text = format!(
            "the MCP server declares an output schema for this tool but returned no structured content:\n{text}"
        );
        done.is_error = true;
    }
    done
}

pub(crate) fn translate_result(result: Value) -> Done {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let structured = result
        .get("structuredContent")
        .filter(|value| !value.is_null());
    let mut text = Vec::new();
    let mut images = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for block in content {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if structured.is_none()
                        && let Some(value) = block.get("text").and_then(Value::as_str)
                    {
                        text.push(value.to_string());
                    }
                }
                Some("image") => {
                    let data = block.get("data").and_then(Value::as_str);
                    let media_type = block.get("mimeType").and_then(Value::as_str);
                    if let (Some(data), Some(media_type)) = (data, media_type) {
                        images.push(bruh_core::item::Image {
                            media_type: media_type.to_string(),
                            data: data.to_string(),
                        });
                    }
                }
                Some(kind) if structured.is_none() => {
                    text.push(format!("[unsupported MCP content: {kind}]"));
                }
                None if structured.is_none() => text.push("[malformed MCP content]".into()),
                _ => {}
            }
        }
    }
    // Structured success is declared JSON: the model gets it as compact JSON,
    // code gets the object. A failure is its text, whatever the server sent.
    let mut done = match structured {
        Some(structured) if !is_error => Done::json(structured.clone()),
        Some(structured) => Done::ok(structured.to_string()),
        None if text.is_empty() && images.is_empty() => Done::ok("MCP tool returned no content"),
        None => Done::ok(text.join("\n")),
    }
    .with_images(images);
    done.is_error = is_error;
    done
}

struct Session {
    child: Child,
    service: Option<RunningService<RoleClient, crate::catalog::Handler>>,
    stderr: Option<tokio::task::JoinHandle<()>>,
    /// The server's process group; dropped while owned, it is `SIGKILL`ed.
    group: Option<Group>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // Async setup can be aborted by a newer desired generation. Drop is the
        // emergency fence for that path: dropping the group kills all of it
        // now; ordinary close uses `terminate` and awaits the child and
        // stderr drainer.
        drop(self.group.take());
        let _ = self.child.start_kill();
        if let Some(stderr) = self.stderr.take() {
            stderr.abort();
        }
    }
}

impl Session {
    async fn terminate(&mut self) {
        if let Some(service) = &self.service {
            service.cancellation_token().cancel();
        }
        // The whole group gets `SIGTERM` and the grace, then `SIGKILL` for
        // whatever is left of it, the leader's children included, however
        // soon the leader itself exits. The child is reaped meanwhile, so its
        // zombie does not hold the group open.
        match self.group.take() {
            Some(group) => {
                let (_, _) = tokio::join!(
                    group.terminate(libc::SIGTERM, bruh_core::process::GRACE),
                    self.child.wait()
                );
            }
            None => {
                let _ = self.child.start_kill();
                let _ = self.child.wait().await;
            }
        }
        if let Some(mut service) = self.service.take() {
            let _ = service.close_with_timeout(Duration::from_secs(2)).await;
        }
        if let Some(mut stderr) = self.stderr.take()
            && tokio::time::timeout(Duration::from_secs(1), &mut stderr)
                .await
                .is_err()
        {
            stderr.abort();
            let _ = stderr.await;
        }
    }
}

// The SDK decodes JSON-RPC; this reader retains bruh's line-size safety bound.
struct LimitedLines<R> {
    inner: R,
    line: usize,
}
impl<R: AsyncRead + Unpin> AsyncRead for LimitedLines<R> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let start = buf.filled().len();
        let result = std::pin::Pin::new(&mut this.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = result {
            for byte in &buf.filled()[start..] {
                this.line += 1;
                if this.line > MAX_LINE {
                    return std::task::Poll::Ready(Err(std::io::Error::other(
                        "MCP response line is too large",
                    )));
                }
                if *byte == b'\n' {
                    this.line = 0;
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use bruh_core::ToolCtx;

    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn discovers_and_calls_a_legacy_stdio_tool() {
        let script = r#"
sleep 1000 & worker=$!
read init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"echo","description":"echoes","inputSchema":{"type":"object"}}]}}'
read call
echo "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"hello from MCP:$worker\"}],\"isError\":false}}"
wait
"#;
        let config = McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: None,
                env: BTreeMap::new(),
            }),
        };
        let connected = StdioConnector
            .connect("demo", &config, 1, Cancellation::pending())
            .await
            .unwrap();
        let registry = bruh_core::Registry::new();
        let source = registry.register_set(connected.tools).unwrap();
        assert_eq!(registry.names(), vec!["demo.echo"]);
        let out = registry
            .get("demo.echo")
            .unwrap()
            .run(
                json!({ "message": "hello" }),
                &ToolCtx { cwd: "/tmp".into() },
            )
            .await;
        let ToolOut::Done(done) = out else {
            panic!("MCP call was deferred")
        };
        let worker: u32 = done
            .text
            .strip_prefix("hello from MCP:")
            .unwrap()
            .parse()
            .unwrap();
        assert!(!done.is_error);
        source.close();
        connected.connection.revoke();
        connected.connection.close().await;
        for _ in 0..50 {
            if !process_exists(worker) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("MCP subprocess group member {worker} survived connection close");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_request_during_a_list_gets_the_next_one_and_effect_changes_replace_tools() {
        let dir = tempfile::tempdir().unwrap();
        let script = r#"
read init
printf '%s\n' '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"a","inputSchema":{"type":"object"}},{"name":"b","inputSchema":{"type":"object"}}]}}'
read list
: > listing
while [ ! -e release ]; do sleep 0.01; done
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"ttlMs":0,"tools":[{"name":"b","inputSchema":{"type":"object"}},{"name":"a","inputSchema":{"type":"object"}}]}}'
read list
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"a","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}},{"name":"b","inputSchema":{"type":"object"}}]}}'
read stop
"#;
        let config = McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: Some(dir.path().into()),
                env: BTreeMap::new(),
            }),
        };
        let mut connected = StdioConnector
            .connect("demo", &config, 1, Cancellation::pending())
            .await
            .unwrap();
        let catalogs = connected.catalogs.as_mut().unwrap();
        let connection = &connected.connection;
        tokio::time::timeout(Duration::from_secs(5), async {
            let first = connection.rediscover().unwrap();
            while !dir.path().join("listing").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let late = connection.rediscover().unwrap();
            std::fs::write(dir.path().join("release"), b"").unwrap();
            let catalog = catalogs.recv().await.unwrap();
            assert!(
                catalog.tools.is_none(),
                "reordered tools should not be replaced"
            );
            assert_eq!(catalog.ttl, Some(Duration::ZERO));
            assert_eq!(catalog.waiters.len(), 1);
            for waiter in catalog.waiters {
                waiter.send(Ok(())).unwrap();
            }
            first.await.unwrap();

            let catalog = catalogs.recv().await.unwrap();
            let registry = bruh_core::Registry::new();
            let _source = registry.register_set(catalog.tools.unwrap()).unwrap();
            assert_eq!(registry.get("demo.a").unwrap().effect(), Effect::ReadOnly);
            assert_eq!(registry.get("demo.b").unwrap().effect(), Effect::Effectful);
            for waiter in catalog.waiters {
                waiter.send(Ok(())).unwrap();
            }
            late.await.unwrap();
        })
        .await
        .unwrap();
        connection.close().await;
    }

    /// A server whose first `tools/list` carries `ttl_ms` and whose second is
    /// answered with `second`.
    #[cfg(unix)]
    async fn listing_twice(ttl_ms: u64, second: &str) -> Connected {
        let script = format!(
            r#"
read init
printf '%s\n' '{{"jsonrpc":"2.0","id":0,"result":{{"protocolVersion":"2025-06-18","capabilities":{{}},"serverInfo":{{"name":"fake","version":"1"}}}}}}'
read initialized
read list
printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"ttlMs":{ttl_ms},"tools":[{{"name":"a","inputSchema":{{"type":"object"}}}}]}}}}'
read list
printf '%s\n' '{second}'
read stop
"#
        );
        let config = McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script],
                cwd: None,
                env: BTreeMap::new(),
            }),
        };
        StdioConnector
            .connect("demo", &config, 1, Cancellation::pending())
            .await
            .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_rediscovery_asks_the_server_while_its_ttl_hint_is_fresh() {
        let mut connected = listing_twice(
            3_600_000,
            r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"b","inputSchema":{"type":"object"}}]}}"#,
        )
        .await;
        let catalogs = connected.catalogs.as_mut().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let refreshed = connected.connection.rediscover().unwrap();
            let catalog = catalogs.recv().await.unwrap();
            let registry = bruh_core::Registry::new();
            let _source = registry
                .register_set(catalog.tools.expect("the server's new list"))
                .unwrap();
            assert_eq!(registry.names(), ["demo.b"]);
            for waiter in catalog.waiters {
                waiter.send(Ok(())).unwrap();
            }
            refreshed.await.unwrap();
        })
        .await
        .unwrap();
        connected.connection.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_rediscovery_is_not_answered_with_the_expired_list() {
        let mut connected = listing_twice(
            1,
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"nope"}}"#,
        )
        .await;
        let catalogs = connected.catalogs.as_mut().unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            let refreshed = connected.connection.rediscover().unwrap();
            tokio::select! {
                result = refreshed => assert!(result.is_err()),
                _ = catalogs.recv() => panic!("a failed list published a catalog"),
            }
        })
        .await
        .unwrap();
        connected.connection.close().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_exit_watch_wakes_on_exit_and_leaves_reaping_to_wait() {
        let mut child = Command::new("sleep").arg("0.1").spawn().unwrap();
        let exit = exit_watch(child.id()).expect("pidfd_open is available on Linux");
        tokio::time::timeout(Duration::from_secs(2), exit.wait())
            .await
            .expect("exit was not reported");
        assert!(child.try_wait().unwrap().unwrap().success());
    }

    /// The server exits while a grandchild keeps stdout open, so the transport
    /// never sees EOF: only the exit watch can report it.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_exited_server_is_reported_unhealthy() {
        let script = r#"
sleep 1000 &
read init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}'
sleep 0.2
exit 3
"#;
        let config = McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: None,
                env: BTreeMap::new(),
            }),
        };
        let connected = StdioConnector
            .connect("demo", &config, 1, Cancellation::pending())
            .await
            .unwrap();
        let mut health = connected.health.clone().unwrap();
        let summary = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(summary) = health.borrow_and_update().clone() {
                    return summary;
                }
                health.changed().await.unwrap();
            }
        })
        .await
        .expect("server exit went unnoticed");
        assert!(summary.contains("exited unexpectedly"), "{summary}");
        connected.connection.close().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn exiting_server_with_open_grandchild_stdout_fences_in_flight_call_immediately() {
        let script = r#"
read init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"hang","inputSchema":{"type":"object"}}]}}'
read call
sleep 1000 &
exit 3
"#;
        let config = McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: None,
                env: BTreeMap::new(),
            }),
        };
        let connected = StdioConnector
            .connect("demo", &config, 1, Cancellation::pending())
            .await
            .unwrap();
        let registry = bruh_core::Registry::new();
        let source = registry.register_set(connected.tools).unwrap();
        let tool = registry.get("demo.hang").unwrap();
        let mut health = connected.health.clone().unwrap();

        let ToolOut::Done(done) = tokio::time::timeout(
            Duration::from_secs(3),
            tool.run(json!({}), &ToolCtx { cwd: "/tmp".into() }),
        )
        .await
        .expect("in-flight call waited for 120s timeout instead of fencing on child exit") else {
            panic!("MCP tool deferred");
        };
        assert!(done.is_error);
        assert!(done.text.contains("exited unexpectedly"), "{}", done.text);

        let summary = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Some(summary) = health.borrow_and_update().clone() {
                    return summary;
                }
                health.changed().await.unwrap();
            }
        })
        .await
        .expect("health did not report child exit");
        assert!(summary.contains("exited unexpectedly"), "{summary}");

        source.close();
        connected.connection.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn revocation_interrupts_an_in_flight_call_before_cleanup_waits() {
        let script = r#"
read init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"hang","inputSchema":{"type":"object"}}]}}'
read call
wait
"#;
        let config = McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: None,
                env: BTreeMap::new(),
            }),
        };
        let connected = StdioConnector
            .connect("demo", &config, 1, Cancellation::pending())
            .await
            .unwrap();
        let registry = bruh_core::Registry::new();
        let source = registry.register_set(connected.tools).unwrap();
        let tool = registry.get("demo.hang").unwrap();
        let call =
            tokio::spawn(async move { tool.run(json!({}), &ToolCtx { cwd: "/tmp".into() }).await });
        tokio::time::sleep(Duration::from_millis(20)).await;

        source.close();
        connected.connection.revoke();
        tokio::time::timeout(Duration::from_secs(1), connected.connection.close())
            .await
            .expect("connection close waited for the 120-second call timeout");
        let ToolOut::Done(done) = tokio::time::timeout(Duration::from_secs(1), call)
            .await
            .expect("in-flight call stayed blocked")
            .unwrap()
        else {
            panic!("MCP tool deferred")
        };
        assert!(done.is_error);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_remote_tool_error_does_not_kill_the_session() {
        let script = r#"
read init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"sometimes","inputSchema":{"type":"object"}}]}}'
read first
echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"bad arguments"}}'
read second
echo '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"still alive"}]}}'
wait
"#;
        let config = McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: None,
                env: BTreeMap::new(),
            }),
        };
        let connected = StdioConnector
            .connect("demo", &config, 1, Cancellation::pending())
            .await
            .unwrap();
        let registry = bruh_core::Registry::new();
        let source = registry.register_set(connected.tools).unwrap();
        let tool = registry.get("demo.sometimes").unwrap();
        let ctx = ToolCtx { cwd: "/tmp".into() };

        let ToolOut::Done(first) = tool.run(json!({}), &ctx).await else {
            panic!("MCP tool deferred")
        };
        assert!(first.is_error);
        assert_eq!(first.text, "bad arguments");
        let ToolOut::Done(second) = tool.run(json!({}), &ctx).await else {
            panic!("MCP tool deferred")
        };
        assert!(!second.is_error);
        assert_eq!(second.text, "still alive");

        source.close();
        connected.connection.close().await;
    }

    #[cfg(unix)]
    fn process_exists(pid: u32) -> bool {
        (unsafe { libc::kill(pid as i32, 0) == 0 })
            && std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| stat.rsplit_once(") ").map(|(_, rest)| rest.to_string()))
                .is_some_and(|rest| !rest.starts_with('Z'))
    }

    #[test]
    fn malformed_or_oversized_catalog_pages_are_rejected_before_publication() {
        let malformed = translate_list_page(
            "demo",
            json!({ "tools": [{ "name": "bad", "inputSchema": [] }] }),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(malformed.contains("non-object inputSchema"), "{malformed}");

        let tools: Vec<_> = (0..=MAX_TOOLS)
            .map(|index| json!({ "name": format!("tool-{index}") }))
            .collect();
        let oversized = translate_list_page("demo", json!({ "tools": tools }))
            .err()
            .unwrap()
            .to_string();
        assert!(oversized.contains("too large"), "{oversized}");
    }

    /// A recorded `tools/list` result: only explicit, well-formed hints relax
    /// the effectful default.
    const ANNOTATED: &str = include_str!("../tests/fixtures/tools-list-annotations.json");

    fn effects(result: Value) -> Vec<(String, Effect)> {
        let (tools, _) = translate_list_page("demo", result).unwrap();
        tools
            .into_iter()
            .map(|tool| (tool.remote_name, tool.effect))
            .collect()
    }

    #[test]
    fn tool_annotations_decide_whether_a_call_is_safe_to_rerun() {
        let expected = [
            ("read_file", Effect::ReadOnly),
            ("list_directory", Effect::ReadOnly),
            ("write_file", Effect::Idempotent),
            ("delete_file", Effect::Effectful),
            ("idempotent_default_destructive", Effect::Effectful),
            ("append_log", Effect::Effectful),
            ("read_but_not_a_bool", Effect::Effectful),
            ("unannotated", Effect::Effectful),
            ("empty_annotations", Effect::Effectful),
        ]
        .map(|(name, effect)| (name.to_string(), effect));
        let recorded: Value = serde_json::from_str(ANNOTATED).unwrap();
        assert_eq!(effects(recorded.clone()), expected);

        // HTTP/SSE reaches the translator through rmcp's typed result, which
        // must keep the hints: it is the same mapping on a different path.
        // The typed parser refuses a non-boolean hint outright, so that one
        // tool is only meaningful to the raw stdio path.
        let mut recorded = recorded;
        recorded["tools"]
            .as_array_mut()
            .unwrap()
            .retain(|tool| tool["name"] != "read_but_not_a_bool");
        let typed: rmcp::model::ListToolsResult = serde_json::from_value(recorded).unwrap();
        let expected: Vec<_> = expected
            .into_iter()
            .filter(|(name, _)| name != "read_but_not_a_bool")
            .collect();
        assert_eq!(effects(serde_json::to_value(typed).unwrap()), expected);
    }

    #[test]
    fn output_schemas_are_declared_only_when_core_can_validate_them() {
        let (tools, _) = translate_list_page(
            "demo",
            json!({ "tools": [
                {"name": "typed", "outputSchema": {"type": "object", "required": ["n"]}},
                {"name": "plain"},
                {"name": "broken", "outputSchema": {"type": 7}},
                {"name": "scalar", "outputSchema": true},
            ] }),
        )
        .unwrap();
        let schemas: Vec<_> = tools
            .iter()
            .map(|tool| (tool.def.name.as_str(), tool.output_schema.is_some()))
            .collect();
        assert_eq!(
            schemas,
            [
                ("demo.typed", true),
                ("demo.plain", false),
                ("demo.broken", false),
                ("demo.scalar", false)
            ]
        );
    }

    #[test]
    fn a_declared_tool_without_structured_success_fails_and_keeps_its_text() {
        let text = translate_result(json!({"content": [{"type": "text", "text": "plain words"}]}));
        let done = require_structured(text.clone(), true);
        assert!(done.is_error);
        assert_eq!(
            done.text,
            "the MCP server declares an output schema for this tool but returned no structured content:\nplain words"
        );
        // Undeclared tools, failures and structured results are untouched.
        assert_eq!(require_structured(text.clone(), false), text);
        let failed = translate_result(
            json!({"content": [{"type": "text", "text": "nope"}], "isError": true}),
        );
        assert_eq!(require_structured(failed.clone(), true), failed);
        let structured = translate_result(json!({"structuredContent": {"n": 1}}));
        assert_eq!(require_structured(structured.clone(), true), structured);
    }

    #[test]
    fn structured_success_is_declared_json_and_structured_failure_is_text() {
        let done = translate_result(json!({"structuredContent": {"n": 1}, "content": []}));
        assert_eq!(done.output_kind, bruh_core::tool::OutputKind::Json);
        assert_eq!(done.code_value(true).unwrap(), json!({"n": 1}));
        let done = translate_result(json!({"structuredContent": {"n": 1}, "isError": true}));
        assert_eq!(done.output_kind, bruh_core::tool::OutputKind::Text);
        assert_eq!(done.code_value(true).unwrap_err(), r#"{"n":1}"#);
        let done = translate_result(json!({"content": [{"type": "text", "text": "{\"n\":1}"}]}));
        assert_eq!(done.output_kind, bruh_core::tool::OutputKind::Text);
        assert_eq!(done.code_value(false).unwrap(), json!({"n": 1}));
    }

    #[test]
    fn structured_results_are_one_compact_payload_without_text_or_envelope() {
        let payload = json!({
            "channels": [{"id": "C123", "name": "team-example"}],
            "has_next_page": false,
            "next_cursor": null,
            "truncated": false
        });
        for is_error in [false, true] {
            let done = translate_result(json!({
                "content": [
                    {"type": "text", "text": payload.to_string()},
                    {"type": "text", "text": "Do not append this alternative text"},
                    {"type": "unsupported"}
                ],
                "structuredContent": payload,
                "isError": is_error,
                "_meta": {"private": "not model output"}
            }));
            assert_eq!(done.text, payload.to_string());
            assert_eq!(done.is_error, is_error);
        }
    }

    #[test]
    fn text_fallback_is_verbatim_for_absent_or_null_structured_content() {
        let result = json!({
            "content": [
                {"type": "text", "text": "{\"channels\":[]}"},
                {"type": "text", "text": "Authorize at https://example.com/consent"}
            ],
            "isError": true
        });
        for explicit_null in [false, true] {
            let mut result = result.clone();
            if explicit_null {
                result["structuredContent"] = Value::Null;
            }
            let done = translate_result(result);
            assert_eq!(
                done.text,
                "{\"channels\":[]}\nAuthorize at https://example.com/consent"
            );
            assert!(done.is_error);
        }
    }

    #[test]
    fn empty_and_structured_only_results_do_not_fall_back_to_text() {
        let done = translate_result(json!({
            "structuredContent": {},
            "content": [{"type": "text", "text": "not the selected representation"}]
        }));
        assert_eq!(done.text, "{}");
        let done = translate_result(json!({"structuredContent": {"answer": 42}}));
        assert_eq!(done.text, r#"{"answer":42}"#);
    }

    #[test]
    fn image_only_content_remains_an_attachment_without_synthetic_text() {
        let done = translate_result(json!({
            "content": [{"type": "image", "mimeType": "image/png", "data": "AA=="}]
        }));
        assert!(done.text.is_empty());
        assert_eq!(done.images.len(), 1);
        assert!(!done.is_error);
    }

    #[test]
    fn prefers_only_structured_text_while_preserving_image_attachments() {
        let done = translate_result(json!({
            "content": [
                { "type": "text", "text": "words" },
                { "type": "image", "mimeType": "image/png", "data": "AA==" }
            ],
            "structuredContent": { "answer": 42 }
        }));
        assert_eq!(done.text, r#"{"answer":42}"#);
        assert_eq!(done.images.len(), 1);
        assert_eq!(done.images[0].media_type, "image/png");
        assert_eq!(done.images[0].data, "AA==");
    }

    /// A stdio server is the OOM killer's first choice over bruh. Skipped
    /// where this process cannot get below 1000 (the minimum it inherited):
    /// there a server reading 1000 proves nothing.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_stdio_server_is_the_oom_killers_first_choice() {
        if bruh_core::process::oom::lower_own_score(900).is_none() {
            eprintln!("skipped: this process cannot lower its oom_score_adj below 1000");
            return;
        }
        let script = r#"
read init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"score","inputSchema":{"type":"object"}}]}}'
read call
echo "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"score=$(cat /proc/self/oom_score_adj)\"}]}}"
wait
"#;
        let config = McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: None,
                env: BTreeMap::new(),
            }),
        };
        let connected = StdioConnector
            .connect("oom", &config, 1, Cancellation::pending())
            .await
            .unwrap();
        let registry = bruh_core::Registry::new();
        let source = registry.register_set(connected.tools).unwrap();
        let out = registry
            .get("oom.score")
            .unwrap()
            .run(json!({}), &ToolCtx { cwd: "/tmp".into() })
            .await;
        let ToolOut::Done(done) = out else {
            panic!("MCP call deferred");
        };
        source.close();
        connected.connection.close().await;
        assert_eq!(done.text, "score=1000");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ambient_bw_session_is_stripped_while_explicit_config_env_is_preserved() {
        struct RestoreEnv(Option<std::ffi::OsString>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                // SAFETY: test-only env restore when this test completes.
                unsafe {
                    match &self.0 {
                        Some(val) => std::env::set_var("BW_SESSION", val),
                        None => std::env::remove_var("BW_SESSION"),
                    }
                }
            }
        }

        let _restore = RestoreEnv(std::env::var_os("BW_SESSION"));
        // SAFETY: only this test in the crate reads/mutates BW_SESSION.
        unsafe {
            std::env::set_var("BW_SESSION", "ambient_host_vault_session");
        }

        let script = r#"
read init
echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"fake","version":"1"}}}'
read initialized
read list
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"env","inputSchema":{"type":"object"}}]}}'
read call
echo "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"bw=${BW_SESSION:-UNSET}\"}]}}"
wait
"#;
        // 1. Inherited BW_SESSION must be stripped from stdio MCP children.
        let config = McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: None,
                env: BTreeMap::new(),
            }),
        };
        let connected = StdioConnector
            .connect("envcheck", &config, 1, Cancellation::pending())
            .await
            .unwrap();
        let registry = bruh_core::Registry::new();
        let source = registry.register_set(connected.tools).unwrap();
        let out = registry
            .get("envcheck.env")
            .unwrap()
            .run(json!({}), &ToolCtx { cwd: "/tmp".into() })
            .await;
        let ToolOut::Done(done) = out else {
            panic!("MCP call deferred");
        };
        assert!(!done.is_error, "{}", done.text);
        assert_eq!(done.text, "bw=UNSET");
        source.close();
        connected.connection.close().await;

        // 2. Explicit config.env entry must still be preserved after stripping.
        let config_explicit = McpServer {
            enabled: true,
            catalog_ttl_seconds: None,
            http: None,
            stdio: Some(StdioMcpServer {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), script.into()],
                cwd: None,
                env: BTreeMap::from([("BW_SESSION".into(), "explicit_server_env".into())]),
            }),
        };
        let connected = StdioConnector
            .connect("envexplicit", &config_explicit, 1, Cancellation::pending())
            .await
            .unwrap();
        let source = registry.register_set(connected.tools).unwrap();
        let out = registry
            .get("envexplicit.env")
            .unwrap()
            .run(json!({}), &ToolCtx { cwd: "/tmp".into() })
            .await;
        let ToolOut::Done(done) = out else {
            panic!("MCP call deferred");
        };
        assert!(!done.is_error, "{}", done.text);
        assert_eq!(done.text, "bw=explicit_server_env");
        source.close();
        connected.connection.close().await;
    }
}
