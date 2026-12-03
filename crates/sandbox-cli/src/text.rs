//! Quiet text output: `key  value` lines for one object, aligned columns for
//! lists, nothing for empty results.

use bruh_sandbox_api::pb;
use buffa::{EnumValue, Enumeration};

/// An enum value without its type prefix, lowercase: `running`.
fn name<E: Enumeration>(value: &EnumValue<E>, prefix: &str) -> String {
    match value.as_known() {
        Some(known) => {
            let name = known.proto_name();
            name.strip_prefix(prefix)
                .unwrap_or(name)
                .to_ascii_lowercase()
        }
        None => value.to_i32().to_string(),
    }
}

fn state(value: &EnumValue<pb::SandboxState>) -> String {
    name(value, "SANDBOX_STATE_")
}

/// `enabled`, with the store size when one was asked for; empty when off.
fn docker(docker: &pb::DockerEngine) -> String {
    match (docker.enabled, docker.storage_bytes) {
        (false, _) => String::new(),
        (true, 0) => "enabled".into(),
        (true, bytes_) => format!("enabled, store {}", bytes(bytes_)),
    }
}

/// A sandbox's network mode; unspecified means none.
fn network(value: &EnumValue<pb::NetworkMode>) -> String {
    if value.as_known() == Some(pb::NetworkMode::NETWORK_MODE_UNSPECIFIED) {
        return "none".into();
    }
    name(value, "NETWORK_MODE_")
}

fn residency(value: &EnumValue<pb::Residency>) -> String {
    name(value, "RESIDENCY_")
}

/// `512 MiB`, `4 GiB`, `100 B`.
pub fn bytes(value: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut unit = 0;
    let mut scaled = value as f64;
    while scaled >= 1024.0 && unit < UNITS.len() - 1 {
        scaled /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value} B")
    } else if scaled.fract() == 0.0 {
        format!("{scaled:.0} {}", UNITS[unit])
    } else {
        format!("{scaled:.1} {}", UNITS[unit])
    }
}

/// `key  value` lines, skipping empty values, keys padded to one column.
fn fields(rows: &[(&str, String)]) -> String {
    let width = rows
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, _)| k.len())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for (key, value) in rows.iter().filter(|(_, v)| !v.is_empty()) {
        out.push_str(&format!("{key:width$}  {value}\n"));
    }
    out
}

/// Aligned columns with a header row; nothing at all for no rows.
fn table(header: &[&str], rows: Vec<Vec<String>>) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut widths: Vec<usize> = header.iter().map(|h| h.len()).collect();
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let header = header.iter().map(|h| h.to_string()).collect();
    for row in std::iter::once(header).chain(rows) {
        let mut line = String::new();
        for (index, (cell, width)) in row.iter().zip(&widths).enumerate() {
            if index + 1 == widths.len() {
                line.push_str(cell);
            } else {
                line.push_str(&format!("{cell:<width$}  "));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn sorted_labels(labels: &buffa::__private::HashMap<String, String>) -> String {
    let mut pairs: Vec<_> = labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
    pairs.sort();
    pairs.join(",")
}

fn image(sandbox: &pb::Sandbox) -> String {
    if !sandbox.image.reference.is_empty() {
        sandbox.image.reference.clone()
    } else {
        sandbox.spec.image.clone()
    }
}

fn resources(resources: &pb::Resources) -> String {
    let mut parts = vec![];
    if resources.cpu_millis != 0 {
        parts.push(format!("cpu {}m", resources.cpu_millis));
    }
    if resources.memory_bytes != 0 {
        parts.push(format!("memory {}", bytes(resources.memory_bytes)));
    }
    if resources.disk_bytes != 0 {
        parts.push(format!("disk {}", bytes(resources.disk_bytes)));
    }
    if resources.cpu_request_millis != 0 {
        parts.push(format!("cpu request {}m", resources.cpu_request_millis));
    }
    if resources.memory_request_bytes != 0 {
        parts.push(format!(
            "memory request {}",
            bytes(resources.memory_request_bytes)
        ));
    }
    if resources.pids_limit != 0 {
        parts.push(format!("pids {}", resources.pids_limit));
    }
    parts.join(", ")
}

pub(super) fn readiness(sandbox: &pb::Sandbox) -> String {
    name(
        &bruh_sandbox_api::lifecycle::readiness(sandbox).into(),
        "CONDITION_STATUS_",
    )
}

pub(super) fn desired(sandbox: &pb::Sandbox) -> String {
    if sandbox.spec.execution == pb::SandboxExecution::SANDBOX_EXECUTION_UNSPECIFIED {
        String::new()
    } else {
        name(&sandbox.spec.execution, "SANDBOX_EXECUTION_")
    }
}

pub fn sandbox(sandbox: &pb::Sandbox) -> String {
    let status = sandbox.status.as_option();
    let condition = status.and_then(|s| s.conditions.iter().find(|c| c.r#type == "Ready"));
    let checkpoint = if sandbox.checkpoint_id.is_empty() {
        String::new()
    } else {
        format!(
            "{} ({})",
            sandbox.checkpoint_id,
            residency(&sandbox.checkpoint_residency)
        )
    };
    fields(&[
        ("id", sandbox.id.clone()),
        ("name", sandbox.name.clone()),
        (
            "state",
            state(status.map(|s| &s.phase).unwrap_or(&sandbox.state)),
        ),
        ("revision", sandbox.revision.to_string()),
        ("desired", desired(sandbox)),
        ("ready", readiness(sandbox)),
        (
            "reason",
            condition.map(|c| c.reason.clone()).unwrap_or_default(),
        ),
        (
            "message",
            condition.map(|c| c.message.clone()).unwrap_or_default(),
        ),
        (
            "generation",
            if sandbox.generation != 0 {
                sandbox.generation.to_string()
            } else {
                String::new()
            },
        ),
        (
            "observed generation",
            status
                .map(|s| s.observed_generation.to_string())
                .unwrap_or_default(),
        ),
        (
            "status version",
            status
                .map(|s| s.status_version.to_string())
                .unwrap_or_default(),
        ),
        (
            "observed at",
            status.map(|s| s.observed_at.clone()).unwrap_or_default(),
        ),
        ("image", image(sandbox)),
        ("platform", sandbox.image.platform.clone()),
        (
            "resources",
            resources(
                sandbox
                    .effective_resources
                    .as_option()
                    .unwrap_or(&sandbox.spec.resources),
            ),
        ),
        ("network", network(&sandbox.spec.network)),
        ("docker", docker(&sandbox.spec.docker)),
        ("snapshot", sandbox.spec.snapshot.clone()),
        ("labels", sorted_labels(&sandbox.labels)),
        ("checkpoint", checkpoint),
        ("incarnation", sandbox.incarnation_id.clone()),
        ("operation", sandbox.operation_id.clone()),
        ("error", sandbox.error.clone()),
        ("host", sandbox.host_id.clone()),
        ("created", sandbox.create_time.clone()),
        ("updated", sandbox.update_time.clone()),
    ])
}

pub fn sandboxes(sandboxes: &[pb::Sandbox]) -> String {
    table(
        &[
            "ID", "NAME", "STATE", "READY", "DESIRED", "REV", "IMAGE", "NETWORK", "LABELS",
            "CREATED",
        ],
        sandboxes
            .iter()
            .map(|s| {
                vec![
                    s.id.clone(),
                    s.name.clone(),
                    state(
                        s.status
                            .as_option()
                            .map(|status| &status.phase)
                            .unwrap_or(&s.state),
                    ),
                    readiness(s),
                    desired(s),
                    s.revision.to_string(),
                    image(s),
                    network(&s.spec.network),
                    sorted_labels(&s.labels),
                    s.create_time.clone(),
                ]
            })
            .collect(),
    )
}

pub fn snapshot(snapshot: &pb::Snapshot) -> String {
    fields(&[
        ("id", snapshot.id.clone()),
        ("name", snapshot.name.clone()),
        ("source", snapshot.source_sandbox_id.clone()),
        ("generation", snapshot.generation_id.clone()),
        ("residency", residency(&snapshot.residency)),
        ("image", snapshot.image.reference.clone()),
        ("referenced by", snapshot.referenced_by.join(",")),
        ("created", snapshot.create_time.clone()),
    ])
}

pub fn snapshots(snapshots: &[pb::Snapshot]) -> String {
    table(
        &["ID", "NAME", "SOURCE", "RESIDENCY", "CREATED"],
        snapshots
            .iter()
            .map(|s| {
                vec![
                    s.id.clone(),
                    s.name.clone(),
                    s.source_sandbox_id.clone(),
                    residency(&s.residency),
                    s.create_time.clone(),
                ]
            })
            .collect(),
    )
}

pub fn operation(operation: &pb::Operation) -> String {
    use pb::__buffa::oneof::operation::Result as OperationResult;
    let error = match (
        operation.error_code.is_empty(),
        operation.error_message.is_empty(),
    ) {
        (true, true) => String::new(),
        (false, true) => operation.error_code.clone(),
        (true, false) => operation.error_message.clone(),
        (false, false) => format!("{}: {}", operation.error_code, operation.error_message),
    };
    let result = match &operation.result {
        Some(OperationResult::Sandbox(s)) => format!("sandbox {} ({})", s.id, state(&s.state)),
        Some(OperationResult::Snapshot(s)) => format!("snapshot {} ({})", s.id, s.name),
        None => String::new(),
    };
    fields(&[
        ("id", operation.id.clone()),
        ("action", operation.action.clone()),
        ("target", operation.target.clone()),
        ("state", name(&operation.state, "OPERATION_STATE_")),
        (
            "outcome",
            if operation.outcome == pb::OperationOutcome::OPERATION_OUTCOME_UNSPECIFIED {
                String::new()
            } else {
                name(&operation.outcome, "OPERATION_OUTCOME_")
            },
        ),
        (
            "generation",
            if operation.generation != 0 {
                operation.generation.to_string()
            } else {
                String::new()
            },
        ),
        ("error", error),
        ("result", result),
    ])
}

/// Preserve the exact operation disposition alongside the observed sandbox.
pub fn lifecycle(sandbox_: &pb::Sandbox, operation_: Option<&pb::Operation>) -> String {
    let mut out = sandbox(sandbox_);
    if let Some(recorded) = operation_ {
        out.push('\n');
        out.push_str(&operation(recorded));
    }
    out
}

pub fn lifecycle_exit(sandbox: &pb::Sandbox, operation: Option<&pb::Operation>) -> i32 {
    if operation.is_none() && (sandbox.generation != 0 || sandbox.status.is_set()) {
        return 2;
    }
    operation_exit(operation)
}

/// Accepted/unknown modern outcomes are deliberately not a successful command.
/// Exit 2 means convergence remains pending; exit 1 is failed/superseded.
pub fn operation_exit(operation: Option<&pb::Operation>) -> i32 {
    let Some(operation) = operation else {
        return 0;
    }; // Legacy synchronous host.
    match bruh_sandbox_api::lifecycle::outcome(operation) {
        pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED => 0,
        pb::OperationOutcome::OPERATION_OUTCOME_FAILED
        | pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED => 1,
        _ => 2,
    }
}

pub fn host(host: &pb::Host) -> String {
    let capabilities = &host.capabilities;
    let mut flags = vec![];
    for (set, name) in [
        (capabilities.pause, "pause"),
        (capabilities.suspend_filesystem, "suspend_filesystem"),
        (capabilities.suspend_memory, "suspend_memory"),
        (capabilities.snapshots, "snapshots"),
        (capabilities.archive, "archive"),
        (capabilities.interactive_exec, "interactive_exec"),
        (capabilities.docker, "docker"),
        (capabilities.live_snapshots, "live_snapshots"),
        (capabilities.resource_requests, "resource_requests"),
        (capabilities.disk_size, "disk_size"),
    ] {
        if set {
            flags.push(name.to_string());
        }
    }
    let networks: Vec<String> = capabilities
        .network_modes
        .iter()
        .map(|mode| name(mode, "NETWORK_MODE_"))
        .collect();
    let sandboxes = if host.max_sandboxes == 0 {
        host.sandboxes.to_string()
    } else {
        format!("{}/{}", host.sandboxes, host.max_sandboxes)
    };
    let pool = host.resource_pool.as_option();
    fields(&[
        ("id", host.id.clone()),
        ("version", host.version.clone()),
        ("runtime", host.runtime.clone()),
        (
            "runtimes",
            capabilities
                .runtimes
                .iter()
                .map(|runtime| name(runtime, "RUNTIME_"))
                .collect::<Vec<_>>()
                .join(","),
        ),
        ("filesystem", host.filesystem_profile.clone()),
        ("sandboxes", sandboxes),
        ("free", bytes(host.free_bytes)),
        ("capabilities", flags.join(",")),
        ("network", networks.join(",")),
        (
            "pool",
            pool.map(|pool| {
                format!(
                    "cpu {}m, memory {}",
                    pool.cpu_millis,
                    bytes(pool.memory_bytes)
                )
            })
            .unwrap_or_default(),
        ),
        (
            "requests",
            pool.map(|pool| {
                format!(
                    "cpu {}m, memory {}",
                    pool.cpu_request_millis,
                    bytes(pool.memory_request_bytes)
                )
            })
            .unwrap_or_default(),
        ),
        (
            "limits",
            pool.map(|pool| {
                format!(
                    "cpu {}m, memory {}",
                    pool.cpu_limit_millis,
                    bytes(pool.memory_limit_bytes)
                )
            })
            .unwrap_or_default(),
        ),
        (
            "memory floor",
            pool.map(|pool| bytes(pool.minimum_available_bytes))
                .unwrap_or_default(),
        ),
        ("check error", host.check_error.clone()),
    ])
}

pub fn guest(guest: &pb::GetGuestResponse) -> String {
    let hold = if guest.hold_token.is_empty() {
        "open".to_string()
    } else {
        format!("held by {}", guest.hold_token)
    };
    fields(&[
        ("version", guest.version.clone()),
        ("active calls", guest.active_calls.to_string()),
        ("fence", hold),
    ])
}

#[cfg(test)]
#[path = "text_tests.rs"]
mod tests;
