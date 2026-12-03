//! Incarnation-owned adaptive balloon controller. Firecracker v1.17.0 exposes
//! cached statistics without a timestamp: only a nonce-validated guest control
//! reply authorizes an inflation decision. API targets are MiB, device pages
//! are 4096 bytes, guest telemetry is bytes. See hostd README for the policy.
use super::{API_SOCKET, VSOCK_SOCKET, api, balloon_policy as policy};
use anyhow::{Context, Result, ensure};
use bruh_sandbox_api::vm;
use serde::Deserialize;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    sync::{Mutex, watch},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior, interval, sleep, timeout},
};
use uuid::Uuid;

const IO_TIMEOUT: Duration = Duration::from_millis(500);
const START_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_secs(1);

#[cfg(test)]
mod stop_tests;
#[cfg(test)]
mod tests;

#[derive(Clone)]
struct Endpoint {
    api: PathBuf,
    vsock: PathBuf,
}

#[derive(Deserialize)]
struct Device {
    deflate_on_oom: bool,
    stats_polling_interval_s: u16,
}

#[derive(Deserialize)]
struct Stats {
    actual_pages: u32,
    target_pages: u32,
    available_memory: Option<u64>,
    total_memory: Option<u64>,
}

impl Endpoint {
    fn new(chroot: &Path) -> Self {
        Self {
            api: chroot.join(API_SOCKET),
            vsock: chroot.join(VSOCK_SOCKET),
        }
    }

    async fn device(&self) -> Result<Option<Device>> {
        let (status, bytes) = timeout(IO_TIMEOUT, api::request(&self.api, "GET", "/balloon", None))
            .await
            .context("balloon device query timed out")??;
        // Firecracker documents 400 for an absent device. No hotplug on restore.
        if status == 400 {
            return Ok(None);
        }
        ensure!(
            status == 200,
            "balloon device query failed ({status}): {}",
            String::from_utf8_lossy(&bytes)
        );
        Ok(Some(
            serde_json::from_slice(&bytes).context("invalid balloon configuration")?,
        ))
    }

    async fn target(&self, amount_mib: u32) -> Result<()> {
        api::call(
            &self.api,
            "PATCH",
            "/balloon",
            Some(&json!({"amount_mib": amount_mib})),
            IO_TIMEOUT,
        )
        .await
        .context("set balloon target")?;
        Ok(())
    }

    async fn sample(&self, epoch: Instant, generation: u64) -> Result<policy::Observation> {
        let sample_started_at = epoch.elapsed();
        let memory = probe(&self.vsock).await?;
        // Read actual/target AFTER the fresh guest sample, so an autonomous OOM
        // deflation while probing is visible as an unsettled/decreased device.
        let value = api::call(&self.api, "GET", "/balloon/statistics", None, IO_TIMEOUT).await?;
        let stats: Stats = serde_json::from_value(value).context("invalid balloon statistics")?;
        // These cached fields prove the guest driver negotiated the stats queue,
        // not freshness. Memory policy uses only the fresh control reply above.
        ensure!(
            stats.available_memory.is_some() && stats.total_memory.is_some_and(|v| v > 0),
            "guest balloon driver has not reported memory statistics"
        );
        Ok(policy::Observation {
            sample_generation: generation,
            sample_started_at,
            total_bytes: memory.total_bytes,
            available_bytes: memory.available_bytes,
            major_faults: memory.major_faults,
            actual_pages: stats.actual_pages,
            target_pages: stats.target_pages,
        })
    }
}

/// A bounded, fresh reply, never a cached Firecracker statistic. A different
/// nonce on every connection prevents old/snapshotted replies being accepted.
async fn probe(socket: &Path) -> Result<vm::MemoryStats> {
    let nonce = Uuid::new_v4().simple().to_string();
    let done = async {
        let mut stream = api::connect_vsock(socket, vm::CONTROL_PORT).await?;
        stream.write_all(&vm::memory_stats_request(&nonce)?).await?;
        let mut reader = BufReader::new(stream).take(vm::LIMIT as u64 + 1);
        let mut line = Vec::new();
        reader.read_until(b'\n', &mut line).await?;
        ensure!(
            line.len() <= vm::LIMIT && line.last() == Some(&b'\n'),
            "incomplete or oversized guest memory reply"
        );
        vm::MemoryStats::from_json(&line, &nonce)
    };
    timeout(IO_TIMEOUT, done)
        .await
        .context("guest memory probe timed out")?
}

/// Explicit lifecycle failure recovery: the freeze stream has been dropped and
/// the controller joined. Never resume inflation after an uncertain thaw.
pub(super) async fn deflate_unmanaged(chroot: &Path) -> Result<()> {
    Endpoint::new(chroot).target(0).await
}

/// Verify cold opt-in boots before they are advertised as ready. Restores keep
/// their saved device shape: unsupported old guests are deflated and unmanaged.
pub(super) async fn prepare(
    chroot: &Path,
    enabled: bool,
    restore: bool,
    config: policy::Config,
) -> Result<Option<Controller>> {
    if !enabled && !restore {
        return Ok(None);
    }
    let below_floor = config.memory_request_bytes < 128 << 20;
    ensure!(
        restore || !below_floor,
        "Firecracker ballooning requires a memory request of at least 128 MiB"
    );
    let endpoint = Endpoint::new(chroot);
    let device = endpoint.device().await?;
    let Some(device) = device else {
        ensure!(restore, "configured balloon device is missing");
        return Ok(None);
    };
    if !enabled || below_floor || !device.deflate_on_oom || device.stats_polling_interval_s == 0 {
        ensure!(
            restore,
            "configured balloon requires OOM deflation and statistics"
        );
        endpoint
            .target(0)
            .await
            .context("deflate an unmanaged restored balloon")?;
        eprintln!(
            "restored balloon left unmanaged with full deflation requested ({}): enabled={enabled}, below request floor={below_floor}, OOM deflation={}, statistics interval={}s",
            endpoint.api.display(),
            device.deflate_on_oom,
            device.stats_polling_interval_s
        );
        return Ok(None);
    }
    let epoch = Instant::now();
    if restore {
        if let Err(error) = endpoint.sample(epoch, 1).await {
            endpoint
                .target(0)
                .await
                .context("deflate restored balloon without fresh guest telemetry")?;
            eprintln!("restored balloon is unmanaged: {error:#}");
            return Ok(None);
        }
    } else {
        let check = async {
            loop {
                match endpoint.sample(epoch, 1).await {
                    Ok(_) => return Ok::<_, anyhow::Error>(()),
                    Err(error) if epoch.elapsed() + Duration::from_millis(100) >= START_TIMEOUT => {
                        return Err(error);
                    }
                    Err(_) => sleep(Duration::from_millis(100)).await,
                }
            }
        };
        timeout(START_TIMEOUT, check)
            .await
            .context("balloon guest readiness timed out")?
            .context("balloon requires a working guest driver and fresh memory probe")?;
    }
    Ok(Some(Controller::spawn(endpoint, config)))
}

struct Gate {
    running: bool,
    frozen: bool,
    policy: policy::State,
    actual_bytes: u64,
    target_bytes: u64,
}
impl Gate {
    fn active(&self) -> bool {
        self.running && !self.frozen
    }
}

#[derive(Clone)]
pub(super) struct Handle(Arc<Mutex<Gate>>);
impl Handle {
    pub(super) async fn running(&self, running: bool) {
        let mut gate = self.0.lock().await;
        if gate.running != running {
            gate.policy.reset_observations();
            gate.running = running;
        }
    }
    pub(super) async fn frozen(&self, frozen: bool) {
        let mut gate = self.0.lock().await;
        if gate.frozen != frozen {
            gate.policy.reset_observations();
            gate.frozen = frozen;
        }
    }
    pub(super) fn snapshot(&self) -> Option<(u64, u64)> {
        let gate = self.0.try_lock().ok()?;
        Some((gate.actual_bytes, gate.target_bytes))
    }
}

/// No runtime Arc is captured by the task. Dropping its owner aborts polling;
/// explicit incarnation teardown cancels and joins it before touching the VM.
pub(super) struct Controller {
    handle: Handle,
    cancel: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}
impl Controller {
    fn spawn(endpoint: Endpoint, config: policy::Config) -> Self {
        let handle = Handle(Arc::new(Mutex::new(Gate {
            running: true,
            frozen: false,
            policy: policy::State::default(),
            actual_bytes: 0,
            target_bytes: 0,
        })));
        let (cancel, mut cancelled) = watch::channel(false);
        let gate = handle.0.clone();
        let task = tokio::spawn(async move {
            let epoch = Instant::now();
            let mut timer = interval(POLL_INTERVAL);
            timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut generation = 0u64;
            let mut last_error = None;
            let mut last_sample_error = None;
            loop {
                tokio::select! {
                    biased;
                    _ = cancelled.changed() => return,
                    _ = timer.tick() => {},
                }
                let tick = async {
                    let mut gate = gate.lock().await;
                    if !gate.active() {
                        return;
                    }
                    generation = generation.saturating_add(1);
                    let sample = match endpoint.sample(epoch, generation).await {
                        Ok(sample) => {
                            gate.actual_bytes = u64::from(sample.actual_pages) * 4096;
                            gate.target_bytes = u64::from(sample.target_pages) * 4096;
                            Some(sample)
                        }
                        Err(error) => {
                            if last_sample_error.is_none_or(|last: Duration| {
                                epoch.elapsed().saturating_sub(last) >= Duration::from_secs(30)
                            }) {
                                eprintln!(
                                    "balloon telemetry unavailable ({}), requesting safe deflation: {error:#}",
                                    endpoint.api.display()
                                );
                                last_sample_error = Some(epoch.elapsed());
                            }
                            None
                        }
                    };
                    let decision = policy::decide(config, &gate.policy, epoch.elapsed(), sample);
                    gate.policy = decision.next_state;
                    if let Some(target) = decision.target_mib
                        && let Err(error) = endpoint.target(target).await
                    {
                        // A failed inflation is not assumed unapplied. Best effort
                        // deflate, then preserve a cooldown even if the API is down.
                        let deflate = endpoint.target(0).await;
                        gate.policy =
                            policy::decide(config, &gate.policy, epoch.elapsed(), None).next_state;
                        if last_error.is_none_or(|last: Duration| {
                            epoch.elapsed().saturating_sub(last) >= Duration::from_secs(30)
                        }) {
                            eprintln!(
                                "balloon control failed ({}, {:?}): {error:#}; safe deflate: {deflate:?}",
                                endpoint.api.display(),
                                decision.reason
                            );
                            last_error = Some(epoch.elapsed());
                        }
                    }
                };
                // Drain admitted I/O before acknowledging explicit stop. Dropping
                // a written PATCH before its ACK could race snapshot capture.
                // Every probe/API request in this tick has a bounded deadline.
                tick.await;
            }
        });
        Self {
            handle,
            cancel,
            task: Some(task),
        }
    }

    pub(super) fn handle(&self) -> Handle {
        self.handle.clone()
    }

    pub(super) async fn stop(mut self) {
        let _ = self.cancel.send(true);
        // Keep the JoinHandle owned until its await completes. If shutdown is
        // cancelled, Drop must still abort it instead of detaching polling I/O.
        if let Some(task) = self.task.as_mut()
            && let Err(error) = task.await
        {
            eprintln!("balloon controller ended unexpectedly: {error}");
        }
        self.task.take();
    }
}
impl Drop for Controller {
    fn drop(&mut self) {
        let _ = self.cancel.send(true);
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}
