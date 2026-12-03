//! Guest connections and host-side admission.
//!
//! Each running incarnation has at most one HTTP/2 connection to its guest,
//! carried over the stdio of `runsc exec … bruh-sandbox-guestd connect
//! /run/bruh/guest.sock`, or a microVM's vsock port. Every proxied call and every host-internal guest
//! call (Hold, Release) multiplexes on it; it is opened on first use, reopened
//! by the next call if the bridge dies, and dropped when the incarnation
//! pauses or stops. Nothing is rebound or replayed across incarnations.
//!
//! [`Gates`] mirrors every catalog record's admission state, so a proxied call
//! is admitted (or refused) without taking the host's authority lock. Host
//! code updates it with every record it saves.

use crate::error::{Code, fault};
use crate::firecracker::Firecracker;
use crate::records::{Reference, SandboxRecord, reference};
use crate::runtime::Runtime;
use anyhow::{Context, Result};
use bruh_sandbox_api::client::{Channel, Transport};
use bruh_sandbox_api::service::GuestServiceClient;
use connectrpc::{ConnectError, ErrorCode};
use futures_util::task::AtomicWaker;
use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::broadcast;

/// Concurrent proxied calls per sandbox.
pub const MAX_ACTIVE: usize = 256;
/// Failure notifications are lossy hints; periodic observation repairs lag.
const FAILURE_HINTS: usize = 256;

/// A failed guest connection, never proof that its runtime exited. Consumers
/// must match the exact incarnation and observe its runtime before acting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestFailure {
    pub sandbox: String,
    pub incarnation: String,
}
/// How long a closing bridge may take to exit after its pipes close.
const BRIDGE_EXIT: Duration = Duration::from_secs(3);
/// Keepalive on a bridge into a guest. A live snapshot freezes the guest with
/// admission open, so the bridge's pings go unanswered while the freeze
/// lasts: the timeout covers the runtime's bound on a freeze plus a minute for
/// the Btrfs snapshot, or a slow freeze would fail every proxied call with the
/// connection. A bridge whose `runsc exec` dies closes its pipes, which fails
/// the connection at once without a ping.
use bruh_sandbox_api::client::KEEPALIVE_INTERVAL;
const BRIDGE_KEEPALIVE_TIMEOUT: Duration =
    Duration::from_secs(crate::runtime::FREEZE_COMMANDS.as_secs() + 60);

/// The bridge child's stdio as one byte stream. Dropping it closes both pipes,
/// which ends the guest-side `connect` process, then reaps the bridge (killing
/// it if it lingers).
pub struct BridgeIo {
    stdout: ChildStdout,
    stdin: Option<ChildStdin>,
    child: Option<Child>,
}

impl BridgeIo {
    pub fn new(mut child: Child) -> Result<Self> {
        Ok(Self {
            stdout: child.stdout.take().context("bridge stdout missing")?,
            stdin: Some(child.stdin.take().context("bridge stdin missing")?),
            child: Some(child),
        })
    }
}

impl Drop for BridgeIo {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let Some(mut child) = self.child.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    if tokio::time::timeout(BRIDGE_EXIT, child.wait())
                        .await
                        .is_err()
                    {
                        let _ = child.kill().await;
                    }
                });
            }
            // kill_on_drop
            Err(_) => drop(child),
        }
    }
}

impl AsyncRead for BridgeIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for BridgeIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_write(cx, buf),
            None => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
        }
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_flush(cx),
            None => Poll::Ready(Ok(())),
        }
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_shutdown(cx),
            None => Poll::Ready(Ok(())),
        }
    }
}

/// How a connection reaches a guest: by bridging into a runtime, or (in
/// tests) by any connector.
pub trait Connector: Send + Sync + 'static {
    fn channel(
        &self,
        gates: Weak<Gates>,
        sandbox: &str,
        incarnation: &str,
        fence: Arc<ConnectionFence>,
    ) -> Channel;
}

/// One connectivity epoch. Disconnecting wakes and fails existing I/O as well
/// as refusing new connections; dropping the cached Channel alone would leave
/// cloned clients and in-flight streams connected to an obsolete guest.
#[derive(Default)]
pub struct ConnectionFence {
    closed: AtomicBool,
    reader: AtomicWaker,
    writer: AtomicWaker,
}

impl ConnectionFence {
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.reader.wake();
        self.writer.wake();
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn check(&self, cx: &TaskContext<'_>, reader: bool) -> io::Result<()> {
        let waker = if reader { &self.reader } else { &self.writer };
        waker.register(cx.waker());
        if self.closed() {
            Err(io::Error::other("guest connection was fenced"))
        } else {
            Ok(())
        }
    }
}

/// Fence transport I/O and report a broken channel once. Intentional host
/// disconnects are not failures, and hints never change admission or intent.
struct GuestStream<T> {
    inner: T,
    gates: Weak<Gates>,
    owner: GuestFailure,
    fence: Arc<ConnectionFence>,
    failed: bool,
}

impl<T> GuestStream<T> {
    fn new(inner: T, gates: Weak<Gates>, owner: GuestFailure, fence: Arc<ConnectionFence>) -> Self {
        Self {
            inner,
            gates,
            owner,
            fence,
            failed: false,
        }
    }

    fn failed(&mut self) {
        if !self.failed && !self.fence.closed() {
            self.failed = true;
            if let Some(gates) = self.gates.upgrade() {
                gates.guest_failed(&self.owner.sandbox, &self.owner.incarnation);
            }
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for GuestStream<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.fence.check(cx, true)?;
        let before = buf.filled().len();
        let remaining = buf.remaining();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(&result, Poll::Ready(Err(_)))
            || (matches!(&result, Poll::Ready(Ok(())))
                && remaining != 0
                && buf.filled().len() == before)
        {
            self.failed();
        }
        result
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for GuestStream<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.fence.check(cx, false)?;
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        if matches!(&result, Poll::Ready(Err(_))) {
            self.failed();
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        self.fence.check(cx, false)?;
        let result = Pin::new(&mut self.inner).poll_flush(cx);
        if matches!(&result, Poll::Ready(Err(_))) {
            self.failed();
        }
        result
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// One byte stream into a guest, whichever runtime carries it.
trait GuestIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> GuestIo for T {}

/// Bridges with `runsc exec`, or dials a microVM's vsock port: an
/// incarnation is Firecracker's when its bundle is.
pub struct RuntimeConnector {
    pub runsc: Option<Runtime>,
    pub firecracker: Option<Firecracker>,
}

impl RuntimeConnector {
    async fn open(&self, incarnation: &str) -> Result<Box<dyn GuestIo>> {
        if let Some(firecracker) = &self.firecracker
            && firecracker.owns(incarnation)
        {
            return Ok(Box::new(firecracker.connect(incarnation).await?));
        }
        let runtime = self
            .runsc
            .as_ref()
            .context("no runtime owns this incarnation")?;
        let child = runtime.spawn_bridge(incarnation).await?;
        Ok(Box::new(BridgeIo::new(child)?))
    }
}

impl Connector for Arc<RuntimeConnector> {
    fn channel(
        &self,
        gates: Weak<Gates>,
        sandbox: &str,
        incarnation: &str,
        fence: Arc<ConnectionFence>,
    ) -> Channel {
        let runtime = self.clone();
        let sandbox = sandbox.to_owned();
        let incarnation = incarnation.to_owned();
        let connector = tower::service_fn(move |_: http::Uri| {
            let runtime = runtime.clone();
            let gates = gates.clone();
            let sandbox = sandbox.clone();
            let incarnation = incarnation.clone();
            let fence = fence.clone();
            async move {
                // A stale channel must never reach a later incarnation, or one
                // that is paused or stopping.
                let current = !fence.closed()
                    && gates
                        .upgrade()
                        .is_some_and(|gates| gates.connectable(&sandbox, &incarnation));
                if !current {
                    return Err(io::Error::other(format!(
                        "incarnation {incarnation} of sandbox {sandbox} is not connectable"
                    )));
                }
                let stream = match runtime.open(&incarnation).await {
                    Ok(stream) => stream,
                    Err(error) => {
                        if !fence.closed()
                            && let Some(gates) = gates.upgrade()
                        {
                            gates.guest_failed(&sandbox, &incarnation);
                        }
                        return Err(io::Error::other(format!("{error:#}")));
                    }
                };
                // Opening can await long enough for the controller to fence
                // or replace this guest. Never hand that stream to a caller.
                if fence.closed() {
                    return Err(io::Error::other(
                        "guest connection was fenced while opening",
                    ));
                }
                let owner = GuestFailure {
                    sandbox,
                    incarnation,
                };
                Ok::<_, io::Error>(hyper_util::rt::TokioIo::new(GuestStream::new(
                    stream, gates, owner, fence,
                )))
            }
        });
        Channel::with_connector_keepalive(connector, KEEPALIVE_INTERVAL, BRIDGE_KEEPALIVE_TIMEOUT)
    }
}

struct Gate {
    name: Option<String>,
    state: String,
    live: bool,
    /// Admitting proxied calls: running and unfenced.
    open: bool,
    /// The running or paused incarnation.
    incarnation: Option<String>,
    /// Whether a connection may be (re)opened: running, and not being paused
    /// or stopped. Lifecycle code clears it before tearing a runtime down.
    connectable: bool,
    /// Counts belong to this incarnation, not the reusable sandbox key.
    active: Arc<AtomicUsize>,
    connection_fence: Arc<ConnectionFence>,
    generation: u64,
    status_version: u64,
    channel: Option<Channel>,
}

#[derive(Default)]
struct Table {
    gates: HashMap<String, Gate>,
    names: HashMap<String, String>,
}

pub struct Gates {
    table: Mutex<Table>,
    connector: Box<dyn Connector>,
    me: Weak<Gates>,
    failures: broadcast::Sender<GuestFailure>,
}

/// One admitted proxied call. Dropping it ends the call's admission.
pub struct Admission {
    gates: Arc<Gates>,
    pub id: String,
    pub incarnation: String,
    active: Arc<AtomicUsize>,
    connection_fence: Arc<ConnectionFence>,
    pub client: GuestServiceClient<Transport>,
}

impl Admission {
    /// Proxy channel errors only request authoritative observation. Application
    /// refusals, caller cancellation and deadlines are not runtime evidence.
    pub fn failed(&self, error: &ConnectError) {
        if !self.connection_fence.closed()
            && matches!(
                error.code,
                ErrorCode::Unavailable | ErrorCode::Unknown | ErrorCode::Internal
            )
        {
            self.gates.guest_failed(&self.id, &self.incarnation);
        }
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Gates {
    pub fn new(connector: impl Connector) -> Arc<Self> {
        Arc::new_cyclic(|me| Self {
            table: Mutex::default(),
            connector: Box::new(connector),
            me: me.clone(),
            failures: broadcast::channel(FAILURE_HINTS).0,
        })
    }

    /// Subscribe to bounded, lossy failure hints. Lag requires a normal resync,
    /// not an inference that any guest or runtime is absent.
    pub fn subscribe_failures(&self) -> broadcast::Receiver<GuestFailure> {
        self.failures.subscribe()
    }

    /// Wake the controller for a still-current connectable incarnation. This
    /// deliberately changes neither the saved spec nor gate admission/state.
    pub fn guest_failed(&self, sandbox: &str, incarnation: &str) {
        let table = self.table.lock().unwrap();
        if table.gates.get(sandbox).is_some_and(|gate| {
            gate.connectable && gate.incarnation.as_deref() == Some(incarnation)
        }) {
            let _ = self.failures.send(GuestFailure {
                sandbox: sandbox.to_owned(),
                incarnation: incarnation.to_owned(),
            });
        }
    }

    /// Mirror a saved record. A new incarnation, or one that stopped running,
    /// fences and drops the old connection. Stale worker snapshots cannot
    /// reopen a newer desired generation or overwrite a newer observation.
    pub fn sync(&self, record: &SandboxRecord) {
        let incarnation = record
            .runtime
            .as_ref()
            .filter(|_| matches!(record.state.as_str(), "running" | "paused"))
            .map(|runtime| runtime.id.clone());
        let mut table = self.table.lock().unwrap();
        let table = &mut *table;
        let gate = table
            .gates
            .entry(record.id.clone())
            .or_insert_with(|| Gate {
                name: None,
                state: String::new(),
                live: true,
                open: false,
                incarnation: None,
                connectable: false,
                active: Arc::default(),
                connection_fence: Arc::default(),
                generation: 0,
                status_version: 0,
                channel: None,
            });
        if (record.generation, record.status_version) < (gate.generation, gate.status_version) {
            return;
        }
        gate.generation = record.generation;
        gate.status_version = record.status_version;
        if let Some(old) = gate.name.take()
            && table.names.get(&old) == Some(&record.id)
        {
            table.names.remove(&old);
        }
        if record.live()
            && let Some(name) = &record.name
        {
            table.names.insert(name.clone(), record.id.clone());
            gate.name = Some(name.clone());
        }
        if gate.incarnation != incarnation {
            gate.connection_fence.close();
            gate.channel = None;
            gate.active = Arc::default();
            gate.connection_fence = Arc::default();
        }
        gate.connectable = incarnation.is_some() && record.state == "running";
        gate.incarnation = incarnation;
        if !gate.connectable {
            gate.connection_fence.close();
            gate.channel = None;
        } else if gate.connection_fence.closed() {
            gate.connection_fence = Arc::default();
        }
        gate.state = record.state.clone();
        gate.live = record.live();
        gate.open = record.admits();
    }

    /// Close a sandbox's connection and refuse new ones until the next sync
    /// that finds it running: before pausing or stopping its runtime.
    pub fn disconnect(&self, id: &str) {
        let mut table = self.table.lock().unwrap();
        if let Some(gate) = table.gates.get_mut(id) {
            gate.connectable = false;
            gate.open = false;
            gate.connection_fence.close();
            gate.channel = None;
        }
    }

    /// Allow connections again: after resuming a paused runtime, before
    /// releasing its guest fence (admission stays closed until the record
    /// says running and unfenced).
    pub fn reconnectable(&self, id: &str) {
        let mut table = self.table.lock().unwrap();
        if let Some(gate) = table.gates.get_mut(id)
            && gate.incarnation.is_some()
        {
            gate.connectable = true;
            if gate.connection_fence.closed() {
                gate.connection_fence = Arc::default();
            }
        }
    }

    /// Disconnect only the captured incarnation, never a replacement.
    pub fn disconnect_for(&self, id: &str, incarnation: &str) {
        let mut table = self.table.lock().unwrap();
        if let Some(gate) = table.gates.get_mut(id)
            && gate.incarnation.as_deref() == Some(incarnation)
        {
            gate.connectable = false;
            gate.open = false;
            gate.connection_fence.close();
            gate.channel = None;
        }
    }

    /// Reopen only the resumed incarnation while public admission is fenced.
    pub fn reconnectable_for(&self, id: &str, incarnation: &str) {
        let mut table = self.table.lock().unwrap();
        if let Some(gate) = table.gates.get_mut(id)
            && gate.incarnation.as_deref() == Some(incarnation)
        {
            gate.connectable = true;
            if gate.connection_fence.closed() {
                gate.connection_fence = Arc::default();
            }
        }
    }

    fn connectable(&self, id: &str, incarnation: &str) -> bool {
        let table = self.table.lock().unwrap();
        table.gates.get(id).is_some_and(|gate| {
            gate.connectable && gate.incarnation.as_deref() == Some(incarnation)
        })
    }

    /// The live sandbox carrying this name.
    pub fn id_of(&self, name: &str) -> Option<String> {
        self.table.lock().unwrap().names.get(name).cloned()
    }

    pub fn active(&self, id: &str) -> usize {
        let table = self.table.lock().unwrap();
        table
            .gates
            .get(id)
            .map_or(0, |gate| gate.active.load(Ordering::Relaxed))
    }

    /// Wait up to `limit` for a sandbox's proxied calls to end. Admission must
    /// already be closed.
    pub async fn drain(&self, id: &str, limit: Duration) -> bool {
        // Capture once: a replacement's calls must neither delay this drain
        // nor be decremented by the old incarnation's Admission drops.
        let active = {
            let table = self.table.lock().unwrap();
            let Some(gate) = table.gates.get(id) else {
                return true;
            };
            gate.active.clone()
        };
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            if active.load(Ordering::Relaxed) == 0 {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// The guest of a sandbox's current incarnation, for host-internal calls.
    /// Not admission-checked: the host calls Hold and Release while fenced.
    pub fn client(&self, id: &str) -> Result<GuestServiceClient<Transport>> {
        self.internal_client(id, None)
    }

    /// An exact-incarnation internal client, including readiness probes while
    /// public Ready is false. Never redirects a stale worker to a replacement.
    pub fn client_for(&self, id: &str, incarnation: &str) -> Result<GuestServiceClient<Transport>> {
        self.internal_client(id, Some(incarnation))
    }

    fn internal_client(
        &self,
        id: &str,
        expected: Option<&str>,
    ) -> Result<GuestServiceClient<Transport>> {
        let mut table = self.table.lock().unwrap();
        let gate = table
            .gates
            .get_mut(id)
            .ok_or_else(|| fault(Code::NotFound, format!("no sandbox {id}")))?;
        let Some(incarnation) = gate.incarnation.clone().filter(|_| gate.connectable) else {
            return Err(fault(
                Code::FailedPrecondition,
                format!("sandbox {id} has no connectable incarnation"),
            ));
        };
        if expected.is_some_and(|expected| expected != incarnation) {
            return Err(fault(
                Code::FailedPrecondition,
                format!("sandbox {id} has a different incarnation"),
            ));
        }
        let fence = gate.connection_fence.clone();
        let channel = gate.channel.get_or_insert_with(|| {
            self.connector
                .channel(self.me.clone(), id, &incarnation, fence)
        });
        Ok(channel.guest_service())
    }

    fn resolve<'t>(table: &'t Table, value: &str) -> Result<(&'t String, &'t Gate), ConnectError> {
        let invalid = |error: anyhow::Error| ConnectError::invalid_argument(format!("{error:#}"));
        let id = match reference(value).map_err(invalid)? {
            Reference::Id(id) => id,
            Reference::Name(name) => table
                .names
                .get(name)
                .map(String::as_str)
                .ok_or_else(|| ConnectError::not_found(format!("no sandbox named {name:?}")))?,
        };
        table
            .gates
            .get_key_value(id)
            .ok_or_else(|| ConnectError::not_found(format!("no sandbox {id}")))
    }

    /// Admit a proxied call to a sandbox (an ID or name).
    pub fn admit(&self, value: &str) -> Result<Admission, ConnectError> {
        let mut table = self.table.lock().unwrap();
        let id = {
            let (id, gate) = Self::resolve(&table, value)?;
            if !gate.open {
                return Err(match gate.state.as_str() {
                    // host.proto: fenced is failed_precondition (wrong
                    // state for now), as on the host services.
                    "running" => ConnectError::failed_precondition(format!(
                        "sandbox {id} is not ready or is fenced by a lifecycle operation"
                    )),
                    "deleted" => {
                        ConnectError::failed_precondition(format!("sandbox {id} was deleted"))
                    }
                    state => ConnectError::failed_precondition(format!(
                        "sandbox {id} is {state}, not running; start it first"
                    )),
                });
            }
            if gate.active.load(Ordering::Relaxed) >= MAX_ACTIVE {
                return Err(ConnectError::resource_exhausted(format!(
                    "sandbox {id} already has {MAX_ACTIVE} active calls"
                )));
            }
            id.clone()
        };
        let gate = table.gates.get_mut(&id).expect("resolved gate");
        let incarnation = gate
            .incarnation
            .clone()
            .expect("open gate has an incarnation");
        let fence = gate.connection_fence.clone();
        let channel = gate.channel.get_or_insert_with(|| {
            self.connector
                .channel(self.me.clone(), &id, &incarnation, fence.clone())
        });
        let client = channel.guest_service();
        let active = gate.active.clone();
        active.fetch_add(1, Ordering::Relaxed);
        drop(table);
        Ok(Admission {
            gates: self.me.upgrade().expect("gates are alive while admitting"),
            id,
            incarnation,
            active,
            connection_fence: fence,
            client,
        })
    }
}

#[cfg(test)]
#[path = "guest_tests.rs"]
pub(crate) mod tests;
