#![cfg(target_os = "linux")]
//! Live tests against a running bruh-sandbox-hostd, through `Channel::host`.
//! They need the host service, gVisor, a Btrfs pool and (for an image tag)
//! registry access, so they are ignored by default:
//!
//! ```sh
//! BRUH_SANDBOX_HOST=/run/bruh-sandbox-dev/hostd.sock \
//! BRUH_SANDBOX_IMAGE=docker.io/library/ubuntu@sha256:… \
//!   cargo test -p bruh-sandbox-hostd --test live -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! The network isolation tests also set up services on this host (a Docker
//! container, a dummy interface) and read the kernel's bridge state, as root
//! through `BRUH_SANDBOX_ROOT` (a command prefix, default `sudo -n`), and
//! clean up after themselves. The Docker one needs `docker.enabled` and
//! `BRUH_SANDBOX_DOCKER_IMAGE` (default `docker-daemon:bruh-sandbox-dind:dev`).
//! The zombie check needs the host on this machine.
use bruh_sandbox_api::client::Channel;
use bruh_sandbox_api::lifecycle::{outcome, readiness};
use bruh_sandbox_api::pb;
use bruh_sandbox_api::pb::__buffa::oneof::{
    exec_request::Input, process_event::Event, write_file_request::Part,
};
use connectrpc::ErrorCode;
use std::time::{Duration, Instant};

const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

fn channel() -> Channel {
    Channel::host(
        std::env::var("BRUH_SANDBOX_HOST").unwrap_or_else(|_| bruh_sandbox_api::HOST_SOCKET.into()),
    )
}

fn image() -> String {
    std::env::var("BRUH_SANDBOX_IMAGE").unwrap_or_else(|_| "docker.io/library/ubuntu:24.04".into())
}

fn docker_image() -> String {
    std::env::var("BRUH_SANDBOX_DOCKER_IMAGE")
        .unwrap_or_else(|_| "docker-daemon:bruh-sandbox-dind:dev".into())
}

fn unique(prefix: &str) -> String {
    format!(
        "{prefix}-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    )
}

async fn create(c: &Channel, name: &str, snapshot: &str) -> pb::Sandbox {
    let spec = if snapshot.is_empty() {
        pb::SandboxSpec {
            image: image(),
            ..Default::default()
        }
    } else {
        pb::SandboxSpec {
            snapshot: snapshot.into(),
            ..Default::default()
        }
    };
    let response = c
        .sandboxes()
        .create_sandbox(pb::CreateSandboxRequest {
            name: name.into(),
            labels: [("suite".to_string(), "hostd-live".to_string())]
                .into_iter()
                .collect(),
            spec: buffa::MessageField::some(spec),
            ..Default::default()
        })
        .await
        .expect("create")
        .into_owned();
    converged(c, response.operation.unwrap()).await
}

async fn get_sandbox(c: &Channel, sandbox: &str) -> pb::Sandbox {
    c.sandboxes()
        .get_sandbox(pb::GetSandboxRequest {
            sandbox: sandbox.into(),
            ..Default::default()
        })
        .await
        .expect("get sandbox")
        .into_owned()
        .sandbox
        .unwrap()
}

async fn get_operation(c: &Channel, id: &str) -> pb::Operation {
    let operation = c
        .operations()
        .get_operation(pb::GetOperationRequest {
            operation_id: id.into(),
            ..Default::default()
        })
        .await
        .expect("get operation")
        .into_owned()
        .operation
        .unwrap();
    assert_eq!(operation.id, id);
    operation
}

/// Poll the exact accepted intent, not whichever operation is latest now.
async fn wait_operation(c: &Channel, accepted: &pb::Operation) -> pb::Operation {
    assert!(!accepted.id.is_empty(), "missing accepted operation ID");
    tokio::time::timeout(LIFECYCLE_TIMEOUT, async {
        loop {
            let operation = get_operation(c, &accepted.id).await;
            assert_eq!(operation.generation, accepted.generation);
            assert_eq!(operation.action, accepted.action);
            assert_eq!(operation.target, accepted.target);
            match outcome(&operation) {
                pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED
                | pb::OperationOutcome::OPERATION_OUTCOME_FAILED
                | pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED => return operation,
                pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED => {
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
                _ => panic!("unknown operation outcome: {operation:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for operation {}", accepted.id))
}

/// Historical convergence does not prove current workload admission.
async fn ready(c: &Channel, sandbox: &str) -> pb::Sandbox {
    tokio::time::timeout(LIFECYCLE_TIMEOUT, async {
        loop {
            let current = get_sandbox(c, sandbox).await;
            if readiness(&current) == pb::ConditionStatus::CONDITION_STATUS_TRUE {
                return current;
            }
            assert_eq!(
                current.spec.execution,
                pb::SandboxExecution::SANDBOX_EXECUTION_RUNNING,
                "sandbox no longer desires Running: {current:?}"
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for sandbox {sandbox} to be Ready"))
}

async fn converged(c: &Channel, accepted: pb::Operation) -> pb::Sandbox {
    let operation = wait_operation(c, &accepted).await;
    assert_eq!(
        outcome(&operation),
        pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
        "operation did not converge: {operation:?}"
    );
    if matches!(operation.action.as_str(), "create" | "start") {
        ready(c, &operation.target).await
    } else {
        get_sandbox(c, &operation.target).await
    }
}

async fn try_delete(c: &Channel, sandbox: &str) -> Result<(), connectrpc::ConnectError> {
    let response = c
        .sandboxes()
        .delete_sandbox(pb::DeleteSandboxRequest {
            sandbox: sandbox.into(),
            ..Default::default()
        })
        .await?
        .into_owned();
    // Convergence includes runtime, working-set and checkpoint cleanup, not
    // merely acceptance of a Deleted target or creation of its tombstone.
    let deleted = converged(c, response.operation.unwrap()).await;
    assert_eq!(state(&deleted), pb::SandboxState::SANDBOX_STATE_DELETED);
    Ok(())
}

async fn delete(c: &Channel, sandbox: &str) {
    try_delete(c, sandbox).await.expect("delete");
}

fn state(sandbox: &pb::Sandbox) -> pb::SandboxState {
    sandbox.state.as_known().unwrap()
}

async fn accept_lifecycle(
    c: &Channel,
    action: &str,
    sandbox: &str,
) -> Result<pb::Operation, connectrpc::ConnectError> {
    let s = c.sandboxes();
    let sandbox = sandbox.to_owned();
    Ok(match action {
        "pause" => s
            .pause_sandbox(pb::PauseSandboxRequest {
                sandbox,
                ..Default::default()
            })
            .await?
            .into_owned()
            .operation
            .unwrap(),
        "start" => s
            .start_sandbox(pb::StartSandboxRequest {
                sandbox,
                ..Default::default()
            })
            .await?
            .into_owned()
            .operation
            .unwrap(),
        _ => s
            .suspend_sandbox(pb::SuspendSandboxRequest {
                sandbox,
                ..Default::default()
            })
            .await?
            .into_owned()
            .operation
            .unwrap(),
    })
}

async fn lifecycle(
    c: &Channel,
    action: &str,
    sandbox: &str,
) -> Result<pb::Sandbox, connectrpc::ConnectError> {
    let operation = accept_lifecycle(c, action, sandbox).await?;
    Ok(converged(c, operation).await)
}

/// Run `bash -c script` through the host's proxy: (exit code, stdout).
async fn run(c: &Channel, sandbox: &str, script: &str) -> (i32, String) {
    ready(c, sandbox).await;
    let mut stream = c
        .sandbox_guest(sandbox)
        .run(pb::RunRequest {
            process: buffa::MessageField::some(pb::ProcessSpec {
                shell: script.into(),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .expect("run");
    let mut out = Vec::new();
    let mut code = None;
    while let Some(message) = stream
        .message::<pb::RunResponse>()
        .await
        .expect("run stream")
    {
        match message
            .to_owned_message()
            .event
            .into_option()
            .and_then(|e| e.event)
        {
            Some(Event::Stdout(bytes)) | Some(Event::Stderr(bytes)) => out.extend(bytes),
            Some(Event::Exited(exited)) => code = Some(exited.exit_code),
            _ => {}
        }
    }
    (
        code.expect("exited"),
        String::from_utf8_lossy(&out).into_owned(),
    )
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

#[tokio::test]
#[ignore = "needs a running bruh-sandbox-hostd"]
async fn host_reports_capabilities_and_a_passing_check() {
    let c = channel();
    let host = c
        .hosts()
        .get_host(pb::GetHostRequest {
            check: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned()
        .host
        .unwrap();
    assert_eq!(host.check_error, "");
    let caps = host.capabilities.as_option().unwrap();
    assert!(caps.pause && caps.suspend_filesystem && caps.snapshots && caps.interactive_exec);
    assert!(!caps.archive && !caps.suspend_memory);
    println!("host {} {} {}", host.id, host.version, host.runtime);
}

#[tokio::test]
#[ignore = "needs a running bruh-sandbox-hostd"]
async fn full_lifecycle_with_names_labels_files_and_snapshots() {
    let c = channel();
    let name = unique("life");
    let sandbox = create(&c, &name, "").await;
    assert_eq!(state(&sandbox), pb::SandboxState::SANDBOX_STATE_RUNNING);
    assert_eq!(sandbox.name, name);
    // Names are unique among live sandboxes.
    let duplicate = c
        .sandboxes()
        .create_sandbox(pb::CreateSandboxRequest {
            name: name.clone(),
            spec: buffa::MessageField::some(pb::SandboxSpec {
                image: image(),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(duplicate.code, ErrorCode::AlreadyExists);
    let listed = c
        .sandboxes()
        .list_sandboxes(pb::ListSandboxesRequest {
            labels: [("suite".to_string(), "hostd-live".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned();
    assert!(listed.sandboxes.iter().any(|s| s.id == sandbox.id));

    // Files and directories through the proxy, by name.
    ready(&c, &name).await;
    let guest = c.sandbox_guest(&name);
    guest
        .make_directory(pb::MakeDirectoryRequest {
            path: "/workspace/dir/sub".into(),
            parents: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let parts = [
        Part::Header(Box::new(pb::WriteFileHeader {
            path: "/workspace/dir/sub/file".into(),
            ..Default::default()
        })),
        Part::Data(b"persisted\n".to_vec()),
    ]
    .map(|part| pb::WriteFileRequest {
        part: Some(part),
        ..Default::default()
    });
    guest
        .write_file(futures_util::stream::iter(parts))
        .await
        .unwrap();
    assert_eq!(
        run(&c, &name, "cat /workspace/dir/sub/file").await,
        (0, "persisted\n".into())
    );

    // Pause, thaw, suspend, cold start: the working set persists.
    let paused = lifecycle(&c, "pause", &name).await.unwrap();
    assert_eq!(state(&paused), pb::SandboxState::SANDBOX_STATE_PAUSED);
    let refused = c
        .sandbox_guest(&name)
        .get_guest(pb::GetGuestRequest::default())
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrorCode::FailedPrecondition);
    lifecycle(&c, "start", &name).await.unwrap();
    assert_eq!(run(&c, &name, "echo thawed").await, (0, "thawed\n".into()));
    let suspended = lifecycle(&c, "suspend", &name).await.unwrap();
    assert_eq!(state(&suspended), pb::SandboxState::SANDBOX_STATE_SUSPENDED);
    assert!(!suspended.checkpoint_id.is_empty());

    // Idempotent request IDs replay the same accepted intent and its outcome.
    let request_id = uuid::Uuid::new_v4().to_string();
    let start = |expected: Option<u64>| pb::StartSandboxRequest {
        sandbox: name.clone(),
        request_id: request_id.clone(),
        expected_revision: expected,
        ..Default::default()
    };
    let first = c
        .sandboxes()
        .start_sandbox(start(Some(suspended.revision)))
        .await
        .unwrap()
        .into_owned();
    let again = c
        .sandboxes()
        .start_sandbox(start(Some(suspended.revision)))
        .await
        .unwrap()
        .into_owned();
    assert_eq!(
        first.sandbox.unwrap().revision,
        again.sandbox.unwrap().revision
    );
    let first_operation = first.operation.unwrap();
    let replayed_operation = again.operation.unwrap();
    assert_eq!(first_operation.id, request_id);
    assert_eq!(first_operation.id, replayed_operation.id);
    assert_eq!(first_operation.generation, replayed_operation.generation);
    converged(&c, first_operation).await;
    let operation = wait_operation(&c, &replayed_operation).await;
    assert_eq!(operation.action, "start");
    assert_eq!(
        outcome(&operation),
        pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED
    );
    let other = c.sandboxes().start_sandbox(start(None)).await.unwrap_err();
    assert_eq!(other.code, ErrorCode::Aborted);
    assert_eq!(
        run(&c, &name, "cat /workspace/dir/sub/file").await,
        (0, "persisted\n".into())
    );

    // A wrong revision is aborted, and the failure is recorded with its code.
    let stale = uuid::Uuid::new_v4().to_string();
    let error = c
        .sandboxes()
        .pause_sandbox(pb::PauseSandboxRequest {
            sandbox: name.clone(),
            request_id: stale.clone(),
            expected_revision: Some(1),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Aborted);
    let recorded = get_operation(&c, &stale).await;
    assert_eq!(
        outcome(&recorded),
        pb::OperationOutcome::OPERATION_OUTCOME_FAILED
    );
    assert_eq!(recorded.error_code, "aborted");

    // Snapshot and clone.
    lifecycle(&c, "suspend", &name).await.unwrap();
    let snap_name = unique("snap");
    let snapshot = c
        .snapshots()
        .create_snapshot(pb::CreateSnapshotRequest {
            sandbox: name.clone(),
            name: snap_name.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned()
        .snapshot
        .unwrap();
    let clone_name = unique("clone");
    let clone = create(&c, &clone_name, &snap_name).await;
    assert_eq!(
        run(&c, &clone.id, "cat /workspace/dir/sub/file").await,
        (0, "persisted\n".into())
    );
    let referenced = c
        .snapshots()
        .delete_snapshot(pb::DeleteSnapshotRequest {
            snapshot: snapshot.id.clone(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(referenced.code, ErrorCode::FailedPrecondition);
    delete(&c, &clone_name).await;
    delete(&c, &name).await;
    // Deletion is idempotent by ID; the name was released with the sandbox.
    delete(&c, &sandbox.id).await;
    c.snapshots()
        .delete_snapshot(pb::DeleteSnapshotRequest {
            snapshot: snapshot.id,
            ..Default::default()
        })
        .await
        .unwrap();
    let gone = c
        .sandboxes()
        .get_sandbox(pb::GetSandboxRequest {
            sandbox: sandbox.id.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned()
        .sandbox
        .unwrap();
    assert_eq!(state(&gone), pb::SandboxState::SANDBOX_STATE_DELETED);
}

#[tokio::test]
#[ignore = "needs a running bruh-sandbox-hostd"]
async fn interactive_exec_and_busy_pause_remains_accepted_and_fenced() {
    let c = channel();
    let name = unique("exec");
    cleaning_up(&c, &[&name], async {
        create(&c, &name, "").await;
        ready(&c, &name).await;
        let guest = c.sandbox_guest(&name);
        let mut call = guest.exec().await.unwrap();
        call.send(pb::ExecRequest {
            input: Some(Input::Start(Box::new(pb::ProcessSpec {
                argv: vec!["cat".into()],
                ..Default::default()
            }))),
            ..Default::default()
        })
        .await
        .unwrap();
        call.send(pb::ExecRequest {
            input: Some(Input::Stdin(b"ping\n".to_vec())),
            ..Default::default()
        })
        .await
        .unwrap();
        let mut out = Vec::new();
        while !out.ends_with(b"ping\n") {
            let message = call
                .message::<pb::ExecResponse>()
                .await
                .unwrap()
                .unwrap()
                .to_owned_message();
            if let Some(Event::Stdout(bytes)) = message.event.into_option().and_then(|e| e.event) {
                out.extend(bytes);
            }
        }
        // Busy convergence is retried, not an RPC error or a forced pause.
        let started = Instant::now();
        let pause = accept_lifecycle(&c, "pause", &name).await.unwrap();
        println!("busy pause acceptance latency {:?}", started.elapsed());
        assert_eq!(
            outcome(&pause),
            pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED
        );
        let deadline = Instant::now() + LIFECYCLE_TIMEOUT;
        loop {
            let pending = get_operation(&c, &pause.id).await;
            assert_eq!(
                outcome(&pending),
                pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED,
                "busy pause should stay pending: {pending:?}"
            );
            let busy = get_sandbox(&c, &name).await;
            assert_ne!(readiness(&busy), pb::ConditionStatus::CONDITION_STATUS_TRUE);
            if busy.status.as_option().is_some_and(|status| {
                status.conditions.iter().any(|condition| {
                    condition.r#type == "Ready"
                        && condition.observed_generation == busy.generation
                        && condition.reason == "GuestBusy"
                })
            }) {
                assert_eq!(state(&busy), pb::SandboxState::SANDBOX_STATE_RUNNING);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "busy pause not observed: {busy:?}"
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        let fenced = guest
            .get_guest(pb::GetGuestRequest::default())
            .await
            .unwrap_err();
        assert_eq!(fenced.code, ErrorCode::FailedPrecondition);

        // Release the workload before waiting on this exact Pause operation.
        // A second Pause would supersede it rather than prove it converged.
        call.close_send();
        let code = tokio::time::timeout(LIFECYCLE_TIMEOUT, async {
            let mut code = None;
            while let Some(message) = call.message::<pb::ExecResponse>().await.unwrap() {
                if let Some(Event::Exited(exited)) = message
                    .to_owned_message()
                    .event
                    .into_option()
                    .and_then(|e| e.event)
                {
                    code = Some(exited.exit_code);
                }
            }
            code
        })
        .await
        .expect("cat did not exit after half-close");
        drop(call);
        assert_eq!(code, Some(0));
        let paused = converged(&c, pause).await;
        assert_eq!(state(&paused), pb::SandboxState::SANDBOX_STATE_PAUSED);
        lifecycle(&c, "start", &name).await.unwrap();
        assert_eq!(
            run(&c, &name, "echo resumed").await,
            (0, "resumed\n".into())
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "needs a running bruh-sandbox-hostd"]
async fn latency_medians() {
    let c = channel();
    let rounds = 7;
    let (mut creates, mut starts, mut clones, mut execs) = (vec![], vec![], vec![], vec![]);
    // Lifecycle helpers include exact-operation convergence and current Ready
    // checks. These are end-to-end latencies, not RPC acceptance timings.
    // Warm the image cache.
    let warm = unique("warm");
    create(&c, &warm, "").await;
    delete(&c, &warm).await;
    for _ in 0..rounds {
        let name = unique("lat");
        let t = Instant::now();
        create(&c, &name, "").await;
        creates.push(t.elapsed());
        run(&c, &name, "true").await;
        for _ in 0..5 {
            let t = Instant::now();
            assert_eq!(run(&c, &name, "true").await.0, 0);
            execs.push(t.elapsed());
        }
        lifecycle(&c, "suspend", &name).await.unwrap();
        let t = Instant::now();
        lifecycle(&c, "start", &name).await.unwrap();
        run(&c, &name, "true").await;
        starts.push(t.elapsed());
        lifecycle(&c, "suspend", &name).await.unwrap();
        let snap = unique("lat-snap");
        c.snapshots()
            .create_snapshot(pb::CreateSnapshotRequest {
                sandbox: name.clone(),
                name: snap.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        let clone = unique("lat-clone");
        let t = Instant::now();
        create(&c, &clone, &snap).await;
        run(&c, &clone, "true").await;
        clones.push(t.elapsed());
        delete(&c, &clone).await;
        delete(&c, &name).await;
        c.snapshots()
            .delete_snapshot(pb::DeleteSnapshotRequest {
                snapshot: snap,
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let full = host_offers_full(&c).await;
    let mut full_creates = Vec::new();
    for _ in 0..rounds {
        if !full {
            break;
        }
        let name = unique("lat-full");
        let t = Instant::now();
        create_full(&c, &name).await;
        full_creates.push(t.elapsed());
        delete(&c, &name).await;
    }
    if full {
        println!(
            "FULL create convergence/Ready median {:?}",
            median(full_creates)
        );
    }
    println!(
        "create convergence/Ready median {:?}",
        median(creates.clone())
    );
    println!(
        "start convergence/Ready from suspended + first command median {:?}",
        median(starts)
    );
    println!(
        "clone convergence/Ready from snapshot + first command median {:?}",
        median(clones)
    );
    println!(
        "exec (current Ready check + proxied Run) median {:?}",
        median(execs)
    );
    assert!(
        median(creates) < Duration::from_millis(100),
        "create convergence/Ready is over budget"
    );
}

async fn create_full(c: &Channel, name: &str) -> pb::Sandbox {
    let response = c
        .sandboxes()
        .create_sandbox(pb::CreateSandboxRequest {
            name: name.into(),
            spec: buffa::MessageField::some(pb::SandboxSpec {
                image: image(),
                network: pb::NetworkMode::NETWORK_MODE_FULL.into(),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .expect("create FULL (enable network.full in the host config)")
        .into_owned();
    converged(c, response.operation.unwrap()).await
}

/// `bash` probes of TCP endpoints: "open", "refused" (an RST: reachable, or
/// the sandbox's own loopback) or "dropped" (no answer within 3 s).
async fn probe(c: &Channel, sandbox: &str, targets: &[String]) -> Vec<String> {
    let script = r#"for t in "$@"; do h=${t%:*}; p=${t#*:}; timeout 3 bash -c "exec 3<>/dev/tcp/$h/$p" 2>/dev/null; case $? in 0) echo open;; 124) echo dropped;; *) echo refused;; esac; done"#;
    let mut command = format!("set -- {}; {script}", targets.join(" "));
    command.push('\n');
    let (code, out) = run(c, sandbox, &command).await;
    assert_eq!(code, 0, "{out}");
    out.lines().map(str::to_owned).collect()
}

/// The host's own IPv4 addresses (LAN, Tailscale, Docker bridges), but not
/// loopback, which inside a sandbox is its own.
fn host_addresses() -> Vec<String> {
    let output = std::process::Command::new("ip")
        .args(["-j", "-4", "addr"])
        .output()
        .expect("ip");
    let links: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    links
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|link| link["addr_info"].as_array().cloned().unwrap_or_default())
        .filter_map(|a| a["local"].as_str().map(str::to_owned))
        .filter(|a| !a.starts_with("127."))
        .collect()
}

#[tokio::test]
#[ignore = "needs a running bruh-sandbox-hostd with network.full and internet access"]
async fn full_network_reaches_out_and_nothing_else() {
    let c = channel();
    let (a, b, none) = (unique("net-a"), unique("net-b"), unique("net-none"));
    let started = Instant::now();
    create_full(&c, &a).await;
    println!("FULL create convergence/Ready {:?}", started.elapsed());
    create_full(&c, &b).await;
    create(&c, &none, "").await;

    assert_eq!(probe(&c, &a, &["1.1.1.1:443".into()]).await, ["open"]);
    let (code, out) = run(&c, &a, "getent ahostsv4 example.com | head -1").await;
    assert_eq!(code, 0, "DNS: {out}");
    let (code, out) = run(
        &c,
        &a,
        r#"exec 3<>/dev/tcp/example.com/80 && printf 'HEAD / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n' >&3 && head -1 <&3"#,
    )
    .await;
    assert!(code == 0 && out.starts_with("HTTP/1.1"), "HTTP: {out}");
    let (_, resolv) = run(&c, &a, "cat /etc/resolv.conf").await;
    assert!(
        resolv.contains("nameserver") && !resolv.contains("127.0.0.53"),
        "{resolv}"
    );

    // Host addresses: the bridge's and every other one are dropped; 127.0.0.1
    // is the sandbox's own loopback.
    let mut targets = vec!["10.88.0.1:22".to_string(), "10.88.0.1:53".to_string()];
    targets.extend(host_addresses().into_iter().map(|a| format!("{a}:22")));
    for (target, result) in targets.iter().zip(probe(&c, &a, &targets).await) {
        assert_eq!(result, "dropped", "{target}");
    }
    assert_eq!(probe(&c, &a, &["127.0.0.1:22".into()]).await, ["refused"]);

    // Another FULL sandbox: dropped, while a closed port of the sandbox's own
    // address answers with a reset.
    let (_, own) = run(&c, &a, "hostname -I").await;
    let (_, other) = run(&c, &b, "hostname -I").await;
    let (own, other) = (own.trim().to_owned(), other.trim().to_owned());
    assert_ne!(own, other);
    assert_eq!(probe(&c, &a, &[format!("{other}:80")]).await, ["dropped"]);
    assert_eq!(probe(&c, &b, &[format!("{own}:80")]).await, ["dropped"]);
    assert_eq!(probe(&c, &a, &[format!("{own}:80")]).await, ["refused"]);

    // NONE has no route out.
    assert_ne!(probe(&c, &none, &["1.1.1.1:443".into()]).await, ["open"]);

    // A cold start keeps FULL, with its namespace recreated.
    lifecycle(&c, "suspend", &a).await.unwrap();
    lifecycle(&c, "start", &a).await.unwrap();
    assert_eq!(probe(&c, &a, &["1.1.1.1:443".into()]).await, ["open"]);
    for name in [&a, &b, &none] {
        delete(&c, name).await;
    }
}

/// Runs `body`, then deletes `sandboxes` however it ended (a panic is raised
/// again afterwards), so a failed run leaves nothing on the host.
async fn cleaning_up(c: &Channel, sandboxes: &[&str], body: impl std::future::Future<Output = ()>) {
    use futures_util::FutureExt;
    let mut outcome = std::panic::AssertUnwindSafe(body).catch_unwind().await;
    for sandbox in sandboxes {
        let cleanup = std::panic::AssertUnwindSafe(async {
            if let Err(error) = try_delete(c, sandbox).await {
                // A body may already have deleted this name, or failed before
                // creating it. Existing IDs still retain their tombstones.
                assert_eq!(error.code, ErrorCode::NotFound, "cleanup: {error}");
            }
        })
        .catch_unwind()
        .await;
        // Attempt every cleanup even if the body or an earlier deletion failed.
        if outcome.is_ok() {
            outcome = cleanup;
        }
    }
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// A command on this host: its stdout, or a panic with its stderr.
fn host(program: &str, args: &[&str]) -> String {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("{program}: {error}"));
    assert!(
        output.status.success(),
        "{program} {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The command line that runs `args` as root on this host.
fn as_root(args: &[&str]) -> Vec<String> {
    let prefix = std::env::var("BRUH_SANDBOX_ROOT").unwrap_or_else(|_| "sudo -n".into());
    prefix
        .split_whitespace()
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect()
}

fn root(args: &[&str]) -> String {
    let command = as_root(args);
    let args: Vec<&str> = command[1..].iter().map(String::as_str).collect();
    host(&command[0], &args)
}

/// Runs a command when dropped, whatever the test did: host cleanup.
struct Undo(Vec<String>);

impl Drop for Undo {
    fn drop(&mut self) {
        let _ = std::process::Command::new(&self.0[0])
            .args(&self.0[1..])
            .output();
    }
}

fn undo(args: &[&str]) -> Undo {
    Undo(args.iter().map(|s| s.to_string()).collect())
}

/// Waits until this host itself connects to `target` (a service starting).
async fn host_connects(target: &str) {
    let address: std::net::SocketAddr = target.parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while std::net::TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_err() {
        assert!(Instant::now() < deadline, "this host cannot reach {target}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Waits until this host itself gets an answer from `target`: a connection
/// or a reset (a closed port of a reachable peer).
async fn host_reaches(target: &str) {
    let address: std::net::SocketAddr = target.parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match std::net::TcpStream::connect_timeout(&address, Duration::from_secs(1)) {
            Ok(_) => return,
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => return,
            Err(_) => {}
        }
        assert!(Instant::now() < deadline, "this host cannot reach {target}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// F1: from a FULL sandbox the internet is reachable, but no local service:
/// not a port Docker publishes with `-p` (DNAT on every host address), not
/// a container on Docker's bridge, not a listener on a dummy interface, not
/// a peer behind a non-uplink interface. Each of them answers this host
/// itself, so a drop is the firewall's.
#[tokio::test]
#[ignore = "needs a running bruh-sandbox-hostd with network.full and internet access, Docker, and root here (BRUH_SANDBOX_ROOT)"]
async fn full_network_reaches_the_internet_but_no_local_service() {
    let c = channel();
    let container = unique("bruh-live");
    let _container = undo(&["docker", "rm", "-f", &container]);
    let server =
        std::env::var("BRUH_SANDBOX_SERVER_IMAGE").unwrap_or_else(|_| "nginx:alpine".into());
    host(
        "docker",
        &["run", "-d", "--name", &container, "-p", "80", &server],
    );
    let published = host("docker", &["port", &container, "80/tcp"]);
    let port = published
        .lines()
        .next()
        .and_then(|line| line.rsplit(':').next())
        .expect("a published port")
        .trim()
        .to_owned();
    let inspect = [
        "inspect",
        "-f",
        "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
        &container,
    ];
    let container_ip = host("docker", &inspect).trim().to_owned();
    assert!(
        !container_ip.is_empty(),
        "the container has no bridge address"
    );
    // A dummy interface carries no route out; its address is the host's.
    let suffix = uuid::Uuid::new_v4();
    let dummy = format!("bsbt{}", &suffix.simple().to_string()[..8]);
    let [.., x, y] = *suffix.as_bytes();
    let local = std::net::Ipv4Addr::new(198, 18, x, y.max(1));
    root(&["ip", "link", "add", &dummy, "type", "dummy"]);
    let _dummy = Undo(as_root(&["ip", "link", "del", &dummy]));
    root(&["ip", "addr", "add", &format!("{local}/32"), "dev", &dummy]);
    root(&["ip", "link", "set", &dummy, "up"]);
    let listener = std::net::TcpListener::bind((local, 0)).unwrap();
    let local_port = listener.local_addr().unwrap().port();
    // Another local network behind a non-uplink interface (as a VPN's): a
    // peer in its own namespace, routing back through this host. A closed
    // port answers with a reset, so it needs no listener.
    let tag = &suffix.simple().to_string()[8..16];
    let (netns, veth) = (format!("bsbt-{tag}"), format!("bsbv{tag}"));
    let gateway = std::net::Ipv4Addr::new(198, 19, x, (y & 0xfc) | 1);
    let peer = std::net::Ipv4Addr::new(198, 19, x, (y & 0xfc) | 2);
    root(&["ip", "netns", "add", &netns]);
    let _netns = Undo(as_root(&["ip", "netns", "del", &netns]));
    let pair = [
        "ip", "link", "add", &veth, "type", "veth", "peer", "name", "peer0",
    ];
    root(&[&pair[..], &["netns", &netns]].concat());
    let _veth = Undo(as_root(&["ip", "link", "del", &veth]));
    root(&["ip", "addr", "add", &format!("{gateway}/30"), "dev", &veth]);
    root(&["ip", "link", "set", &veth, "up"]);
    let inside = ["ip", "-n", &netns];
    root(
        &[
            &inside[..],
            &["addr", "add", &format!("{peer}/30"), "dev", "peer0"],
        ]
        .concat(),
    );
    root(&[&inside[..], &["link", "set", "peer0", "up"]].concat());
    root(
        &[
            &inside[..],
            &["route", "add", "default", "via", &gateway.to_string()],
        ]
        .concat(),
    );
    let services = [
        format!("127.0.0.1:{port}"),
        format!("{container_ip}:80"),
        format!("{local}:{local_port}"),
    ];
    for service in &services {
        host_connects(service).await;
    }
    host_reaches(&format!("{peer}:9")).await;

    let sandbox = unique("net-local");
    cleaning_up(&c, &[&sandbox], async {
        create_full(&c, &sandbox).await;
        assert_eq!(probe(&c, &sandbox, &["1.1.1.1:443".into()]).await, ["open"]);
        let (code, out) = run(&c, &sandbox, "getent ahostsv4 example.com | head -1").await;
        assert_eq!(code, 0, "DNS: {out}");
        // The published port on every host address (the bridge's, the LAN's,
        // Docker's, Tailscale's, the dummy's), the container itself, the
        // dummy interface's listener and the peer behind the veth.
        let mut targets: Vec<String> = host_addresses()
            .into_iter()
            .map(|address| format!("{address}:{port}"))
            .collect();
        assert!(
            targets.contains(&format!("10.88.0.1:{port}")),
            "{targets:?}"
        );
        targets.extend(services[1..].iter().cloned());
        targets.push(format!("{peer}:9"));
        let results = probe(&c, &sandbox, &targets).await;
        assert_eq!(results.len(), targets.len());
        for (target, result) in targets.iter().zip(&results) {
            assert_eq!(result, "dropped", "{target}");
        }
    })
    .await;
    drop(listener);
}

async fn create_docker(c: &Channel, name: &str) -> pb::Sandbox {
    let response = c
        .sandboxes()
        .create_sandbox(pb::CreateSandboxRequest {
            name: name.into(),
            spec: buffa::MessageField::some(pb::SandboxSpec {
                image: docker_image(),
                network: pb::NetworkMode::NETWORK_MODE_FULL.into(),
                docker: buffa::MessageField::some(pb::DockerEngine {
                    enabled: true,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .expect("create a Docker sandbox (enable docker.enabled in the host config)")
        .into_owned();
    converged(c, response.operation.unwrap()).await
}

/// A sandbox's address, from inside (FULL without Docker: its only one).
async fn address(c: &Channel, sandbox: &str) -> String {
    let (code, out) = run(c, sandbox, "hostname -I").await;
    assert_eq!(code, 0, "{out}");
    let address = out.trim().to_owned();
    assert!(!address.contains(' '), "one address: {address}");
    address
}

/// A sandbox's `eth0` address and MAC, from inside (gVisor has no
/// /sys/class/net; the image needs `ip`).
async fn identity(c: &Channel, sandbox: &str) -> (String, String) {
    let (code, out) = run(c, sandbox, "ip -j addr show dev eth0").await;
    assert_eq!(code, 0, "{out}");
    let links: serde_json::Value = serde_json::from_str(&out).unwrap();
    let link = &links[0];
    let address = link["addr_info"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["family"] == "inet")
        .and_then(|a| a["local"].as_str())
        .unwrap_or_else(|| panic!("no IPv4 address: {out}"));
    (
        address.to_owned(),
        link["address"].as_str().unwrap().to_owned(),
    )
}

/// F2: each bridge port is pinned to its sandbox's address and MAC. The
/// kernel holds the pinning as intended (port flags, static FDB entry,
/// permanent neighbour, nft set element), and root inside a Docker sandbox,
/// with standard interface configuration, gets no traffic through with an
/// address it was not assigned (another sandbox's, or a free one) or with
/// another sandbox's MAC, while its own still works and the other sandbox is
/// unaffected.
#[tokio::test]
#[ignore = "needs a running bruh-sandbox-hostd with network.full, docker.enabled and internet access, and root here (BRUH_SANDBOX_ROOT)"]
async fn full_network_pins_each_port_to_its_sandboxs_address_and_mac() {
    let c = channel();
    let (a, b) = (unique("pin-a"), unique("pin-b"));
    cleaning_up(&c, &[&a, &b], async {
        create_docker(&c, &a).await;
        create_full(&c, &b).await;
        let (a_address, a_mac) = identity(&c, &a).await;
        let b_address = address(&c, &b).await;

        // The kernel's side of A's port.
        let neighbours = root(&["ip", "-j", "neigh", "show", &a_address, "dev", "bruh-sb0"]);
        let neighbours: serde_json::Value = serde_json::from_str(&neighbours).unwrap();
        assert_eq!(neighbours[0]["lladdr"], a_mac.as_str(), "{neighbours}");
        assert!(
            neighbours[0]["state"].to_string().contains("PERMANENT"),
            "{neighbours}"
        );
        let fdb: serde_json::Value =
            serde_json::from_str(&host("bridge", &["-j", "fdb", "show", "br", "bruh-sb0"])).unwrap();
        let entries: Vec<&serde_json::Value> = fdb
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["mac"] == a_mac.as_str())
            .collect();
        assert!(
            entries.iter().all(|entry| entry["state"] == "static"),
            "{entries:?}"
        );
        let veth = entries
            .first()
            .and_then(|entry| entry["ifname"].as_str())
            .expect("an FDB entry for A's MAC")
            .to_owned();
        let link: serde_json::Value =
            serde_json::from_str(&host("bridge", &["-j", "-d", "link", "show", "dev", &veth]))
                .unwrap();
        let port = &link[0];
        assert_eq!(port["master"], "bruh-sb0", "{link}");
        for (flag, value) in [
            ("learning", false),
            ("flood", false),
            ("mcast_flood", false),
            ("isolated", true),
        ] {
            assert_eq!(port[flag], value, "{flag}: {link}");
        }
        let set = root(&["nft", "list", "set", "bridge", "bruh_sandbox", "ports"]);
        assert!(
            set.contains(&format!("\"{veth}\" . {a_mac} . {a_address}")),
            "{set}"
        );

        // Inside A: root in a nested container on A's network stack takes
        // B's address, a free one (from the subnet's end, which leases reach
        // last) and B's MAC, each read back before it is used.
        let free = "10.88.255.254";
        let b_neighbour = root(&["ip", "-j", "neigh", "show", &b_address, "dev", "bruh-sb0"]);
        let b_neighbour: serde_json::Value = serde_json::from_str(&b_neighbour).unwrap();
        let b_mac = b_neighbour[0]["lladdr"].as_str().expect("B's neighbour entry");
        let nested = std::env::var("BRUH_SANDBOX_NESTED_IMAGE")
            .unwrap_or_else(|_| "docker.io/library/alpine:3.20".into());
        let script = format!(
            r#"set -u
docker pull -q {nested} >/dev/null || exit 9
exec docker run --rm --privileged --network host {nested} sh -c '
# iproute2 configures links over netlink; busybox uses ioctls gVisor lacks.
apk add -q --no-cache iproute2 >/dev/null 2>&1 || exit 9
reach() {{ if ping -c 2 -W 3 -I "$1" 1.1.1.1 >/dev/null 2>&1; then echo "$2 reached"; else echo "$2 blocked"; fi; }}
reach {a_address} assigned
for x in {b_address} {free}; do
  ip addr add "$x/32" dev eth0 || exit 10
  ip -4 -o addr show dev eth0 | grep -q " $x/32 " || exit 11
  reach "$x" "$x"
  ip addr del "$x/32" dev eth0 || exit 12
done
ip link set dev eth0 address {b_mac} || exit 13
ip link show dev eth0 | grep -q "link/ether {b_mac} " || exit 14
reach {a_address} "B'"'"'s MAC"
ip link set dev eth0 address {a_mac} || exit 15
reach {a_address} restored
'"#
        );
        let (code, out) = run(&c, &a, &script).await;
        println!("{out}");
        assert_eq!(code, 0, "{out}");
        assert_eq!(
            out.lines().collect::<Vec<_>>(),
            [
                "assigned reached".to_string(),
                format!("{b_address} blocked"),
                format!("{free} blocked"),
                "B's MAC blocked".into(),
                "restored reached".into(),
            ],
            "{out}"
        );
        // The other sandbox is unaffected.
        assert_eq!(probe(&c, &b, &["1.1.1.1:443".into()]).await, ["open"]);
        assert_eq!(address(&c, &b).await, b_address);
    })
    .await;
}

/// Zombie children of process `parent`, from /proc.
fn zombie_children(parent: i32) -> Vec<String> {
    let mut zombies = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let mut fields = stat[close + 1..].split_whitespace();
        let (state, ppid) = (fields.next(), fields.next());
        if state == Some("Z") && ppid == Some(parent.to_string().as_str()) {
            zombies.push(stat[..=close].to_owned());
        }
    }
    zombies
}

/// Launches leave nothing unreaped in the host: runsc's helpers that hostd
/// adopts (gVisor's fd-parking process, outside the sandbox's cgroup) are
/// reaped by the teardown.
#[tokio::test]
#[ignore = "needs a running bruh-sandbox-hostd on this machine"]
async fn launches_leave_no_zombies_in_the_host() {
    let socket =
        std::env::var("BRUH_SANDBOX_HOST").unwrap_or_else(|_| bruh_sandbox_api::HOST_SOCKET.into());
    let socket = socket.trim_start_matches("unix://").to_owned();
    let hostd = tokio::net::UnixStream::connect(&socket)
        .await
        .unwrap()
        .peer_cred()
        .unwrap()
        .pid()
        .expect("hostd's PID");
    let c = channel();
    let name = unique("reap");
    cleaning_up(&c, &[&name], async {
        create(&c, &name, "").await;
        assert_eq!(run(&c, &name, "true").await.0, 0);
        lifecycle(&c, "suspend", &name).await.unwrap();
        // A second incarnation.
        lifecycle(&c, "start", &name).await.unwrap();
        assert_eq!(run(&c, &name, "true").await.0, 0);
        delete(&c, &name).await;
    })
    .await;
    // Tokio reaps its own commands as they exit: allow it a moment.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let zombies = zombie_children(hostd);
        if zombies.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "hostd ({hostd}) leaves zombie children: {zombies:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn host_offers_full(c: &Channel) -> bool {
    let host = c
        .hosts()
        .get_host(pb::GetHostRequest::default())
        .await
        .unwrap()
        .into_owned()
        .host
        .unwrap();
    host.capabilities
        .as_option()
        .unwrap()
        .network_modes
        .contains(&pb::NetworkMode::NETWORK_MODE_FULL.into())
}
