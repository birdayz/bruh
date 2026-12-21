//! Script's `compute.*` namespace, backed by the session's shared control plane.
//! Schemas reuse the control plane's field definitions; methods supply the action.
use super::ComputeTool;
use bruh_core::{
    Registry,
    tool::{Exposure, Tool, ToolCtx, ToolDef, ToolOut, ToolSet},
};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) fn register(registry: &Registry, compute: &Arc<ComputeTool>) -> anyhow::Result<()> {
    let base = compute.definition();
    let fields = base.parameters["properties"].as_object().unwrap();
    let mut set = ToolSet::new();
    for action in fields["action"]["enum"].as_array().unwrap() {
        let action = action.as_str().unwrap();
        let (description, required, optional) = contract(action);
        let properties: serde_json::Map<_, _> = required
            .iter()
            .chain(optional)
            .map(|&name| (name.to_owned(), fields[name].clone()))
            .collect();
        let method = Method {
            compute: compute.clone(),
            action: action.to_owned(),
            agent: compute.catalog.root(),
        };
        let definition = ToolDef {
            name: format!("compute.{action}"),
            description: description.into(),
            parameters: json!({
                "type":"object", "properties":properties,
                "required":required, "additionalProperties":false
            }),
            asyncness: base.asyncness,
            concurrency: base.concurrency,
            doc: None,
        };
        set.push(Arc::new(method), definition);
    }
    registry.register_set(set)?.set_exposure(Exposure::Nested)?;
    Ok(())
}

type Contract = (
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
);

fn contract(action: &str) -> Contract {
    match action {
        "list" => (
            "List local, every SSH provider's computer and every saved sandbox: selected frozen runtimes and effective resource requests/caps, whether this agent is attached (its calls run there), whether this session has it connected and which agents are attached, working directories, capabilities, diagnostics, mounts and forwards. runtime_offers reports current provider runtime offers, resource_requests and disk_size capabilities and resource_pool status through passive discovery; unreachable offers stay unknown, never fallback. Inventory is data, not schema.",
            &[],
            &[],
        ),
        "providers" => (
            "List configured compute providers, advertised runtime offers, resource_requests and disk_size capabilities, resource_pool budgets/active sums, and optional lifecycle/snapshot capabilities without provisioning a sandbox. Runtime discovery is passive; an unavailable host reports unknown offers and a diagnostic, never invented support.",
            &[],
            &[],
        ),
        "provider_add" => (
            "Check and save a provider template, never provision a sandbox. Choose gce, sandbox_host, substrate, or Docker host/context; they are mutually exclusive. Return blockers for explicit host-side setup; never silently trust host keys, authorize keys or install software. Docker DinD requires privileged:true and weakens host isolation; trusted workloads only. sandbox_host docker:true runs Docker inside its selected runtime and requires network full.",
            &["provider"],
            &[
                "host",
                "context",
                "substrate",
                "sandbox_host",
                "gce",
                "image",
                "privileged",
                "dind",
                "filesystem",
            ],
        ),
        "provider_check" => (
            "Diagnose a saved provider without provisioning a sandbox or repairing host configuration.",
            &["provider"],
            &[],
        ),
        "provider_remove" => (
            "Remove only a provider template, refusing while saved sandboxes reference it. Retain contexts, keys and remote resources.",
            &["provider"],
            &[],
        ),
        "create" => (
            "Provision or recover a named sandbox; attaches nothing (call compute.attach to run there). Save its identity and frozen provider settings before provisioning. Optional CPU/RAM caps and sandbox_host runtime apply at creation; retries cannot resize or change runtimes. sandbox_host Firecracker-only disk_bytes sets virtual disk capacity (e.g. 137438953472 for 128 GiB), requiring advertised disk_size: at least 1 GiB, multiple of 4096 bytes, at most i64::MAX. Omit for host default or snapshot inheritance. Warm clones retain exact disk capacity; filesystem clones may grow, never shrink. This is not RAM or docker_storage_bytes. sandbox_host-only cpu_request_millis/memory_request_bytes set positive admission baselines <= caps when advertised resource_requests is true. Omit for caps, or inherit warm-snapshot baselines. CPU requests determine relative shares under contention; idle capacity can burst to caps. Memory is on demand; baseline is not guaranteed resident RAM. Requests and caps are frozen; warm clones must retain all effective resources. Pick gvisor for light/fast work, or an offered firecracker real-kernel microVM for Kubernetes, kernel features and heavier builds. No runtime fallback. A gVisor snapshot may upgrade into a new Firecracker clone; Firecracker snapshots cannot downgrade. Snapshot clones have independent writable state; Substrate memory clones must retain the captured size. Filesystem overrides are Docker-only; other backends own their storage policy. gce: cpu_millis (whole vCPUs), memory_bytes (multiple of 256 MiB), disk_bytes (whole GiB), spot (Spot VM) and max_run_duration_secs (GCE stops the VM after that much running time, even without bruh) apply at creation and are frozen; a snapshot ID clones from the instant snapshot in its zone, else the standard snapshot.",
            &["computer", "provider"],
            &[
                "snapshot",
                "cpu_millis",
                "memory_bytes",
                "disk_bytes",
                "spot",
                "max_run_duration_secs",
                "cpu_request_millis",
                "memory_request_bytes",
                "runtime",
                "filesystem",
            ],
        ),
        "inspect" => (
            "Inspect a saved sandbox's actual state, capabilities and lifecycle revision without activating it.",
            &["computer"],
            &[],
        ),
        "attach" => (
            "From now on run ALL of this agent's machine tools (bash, read, write, edit, Node fs and child processes) on a computer: an SSH provider or a saved sandbox. Nothing falls back to the controller; local-only tools (browser, desktop) are refused while attached. Only this agent moves; other agents may attach the same computer and share its connection. Lasts for this session. Never provisions a replacement or starts a stopped sandbox; call compute.start explicitly. A spawn-pinned agent cannot attach another computer. computer:'local' detaches.",
            &["computer"],
            &[],
        ),
        "detach" => (
            "Return this agent's machine tools to the local computer. The computer, its mounts and forwards, and other agents attached to it are unaffected; already accepted work keeps its target. A spawn-pinned agent cannot detach.",
            &[],
            &[],
        ),
        "mount" => (
            "Mount an existing Docker, sandbox_host or gce workspace via SSHFS on the controller. Requires controller SSHFS/FUSE and the image's SFTP server; never install packages or expose a port. Read-only by default; mount survives detach. Unmount before deletion. Run native builds inside the sandbox, not over this mount. Host Git/gh requires trusted repository configuration and hooks.",
            &["computer", "mountpoint"],
            &["read_only"],
        ),
        "unmount" => (
            "Close this session's workspace mount or failed mount record. An optional mountpoint must match the recorded mount.",
            &["computer"],
            &["mountpoint"],
        ),
        "forward_port" => (
            "Forward a session-owned controller-loopback TCP port to sandbox loopback on Docker, sandbox_host or gce. Start the service separately with sandbox tools. Omit local_port or use 0 to select a free port. Close before deletion; session exit cleans up.",
            &["computer", "remote_port"],
            &["local_port"],
        ),
        "unforward_port" => (
            "Close a session-owned TCP forward identified by its returned controller-local port.",
            &["computer", "local_port"],
            &[],
        ),
        "ssh_config" => (
            "gce only, VM running: pin the VM's host keys and write a controller OpenSSH config (0600, no secrets) for one host with the options of connect, IAP through bruh's own token. Returns host, config_file, ssh (\"ssh -F <file> <host>\"), git_ssh_command and rsync_rsh. Use for git push, rsync, scp and tar | ssh: one stream, far faster than SSHFS for many small files. Repeat after a stop/start (the external IP may change). Other backends: unsupported.",
            &["computer"],
            &[],
        ),
        "delete" => (
            "Permanently delete a managed sandbox, terminate its work and reclaim owned storage. Close mounts and forwards first. Never delete host bind directories.",
            &["computer"],
            &[],
        ),
        "snapshot" => (
            "Capture managed sandbox state under a new provider-scoped name; repeating the name returns the original capture. Requires provider/storage support. Close mounts/forwards first except sandbox_host and gce, which capture the running filesystem live. Docker captures disk, not nested Docker data; Substrate captures memory/rootfs/durable directories through suspend/tag/resume. Secrets in files are retained. Supported idle computers stay active; unsupported active operations are refused, not cancelled. Uncertain failures may leave the source suspended or its checkpoint gate closed.",
            &["computer", "snapshot"],
            &[],
        ),
        "list_snapshots" => (
            "List immutable snapshot IDs owned by a provider. Use returned IDs, not mutable tags, when cloning or deleting snapshots.",
            &["provider"],
            &[],
        ),
        "delete_snapshot" => (
            "Delete an owned immutable snapshot ID, refusing saved sandbox references. Never globally prune images or caches.",
            &["provider", "snapshot"],
            &[],
        ),
        "pause" | "start" | "suspend_filesystem" => (
            "Explicit sandbox lifecycle mutation. pause retains RAM; start thaws or cold-starts without activating tools; suspend_filesystem cold-stops without process continuation. This compute surface exposes only filesystem suspension; the direct bruh sandbox CLI also supports advertised Firecracker memory suspension. Requires expected_revision from inspect. Journal operation_id before submission; retry or look it up to recover uncertain outcomes, never assume rollback.",
            &["computer", "expected_revision"],
            &["operation_id"],
        ),
        "archive" | "evict" | "hydrate" => (
            "Mutate an immutable checkpoint only when the provider advertises the capability. Requires expected_revision from inspect_snapshot. Journal operation_id before submission and look up uncertain outcomes; never implicitly hydrate or start a sandbox.",
            &["provider", "checkpoint", "expected_revision"],
            &["operation_id"],
        ),
        "inspect_snapshot" => (
            "Inspect an immutable checkpoint's residency and revision independently of its source sandbox.",
            &["provider", "checkpoint"],
            &[],
        ),
        "operation" => (
            "Look up a durable mutation UUID and its historical disposition. A creation request ID instead inspects the sandbox's current state. Optionally restrict lookup to one provider.",
            &["operation_id"],
            &["provider"],
        ),
        _ => unreachable!("unknown compute action {action}"),
    }
}

struct Method {
    compute: Arc<ComputeTool>,
    action: String,
    /// Whose attachment `attach`/`detach` move and `list` reports.
    agent: Arc<bruh_computers::Attachment>,
}

#[async_trait::async_trait]
impl Tool for Method {
    fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self {
            compute: self.compute.clone(),
            action: self.action.clone(),
            agent: self.compute.catalog.agent(agent),
        }))
    }
    async fn run(&self, mut args: Value, ctx: &ToolCtx) -> ToolOut {
        let Some(args_object) = args.as_object_mut() else {
            return ToolOut::err("compute arguments must be an object");
        };
        if args_object.contains_key("action") {
            return ToolOut::err("compute methods do not accept an action argument");
        }
        args_object.insert("action".into(), self.action.clone().into());
        self.compute.run_as(args, ctx, &self.agent).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_covers_all_actions_with_method_specific_schemas() {
        let directory = tempfile::tempdir().unwrap();
        let compute = Arc::new(super::super::sandbox_host_tests::tool(directory.path()));
        let registry = Registry::new();
        compute.register(&registry).unwrap();
        let snapshot = registry.snapshot();
        let actions = compute.definition().parameters["properties"]["action"]["enum"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(snapshot.all_specs().len(), actions.len());
        assert!(snapshot.get("compute").is_none());
        for action in actions {
            let name = format!("compute.{}", action.as_str().unwrap());
            assert_eq!(snapshot.source_exposure(&name), Some(Exposure::Nested));
            let definition = snapshot
                .all_specs()
                .into_iter()
                .find(|spec| spec.name == name)
                .unwrap();
            assert!(definition.parameters["properties"].get("action").is_none());
            assert_eq!(definition.parameters["additionalProperties"], false);
        }
        let specs = snapshot.all_specs();
        let schema = |name| {
            &specs
                .iter()
                .find(|spec| spec.name == name)
                .unwrap()
                .parameters
        };
        assert_eq!(schema("compute.list")["properties"], json!({}));
        assert_eq!(
            schema("compute.create")["required"],
            json!(["computer", "provider"])
        );
        assert!(
            schema("compute.create")["properties"]
                .get("cpu_millis")
                .is_some()
        );
        assert!(
            schema("compute.create")["properties"]
                .get("mountpoint")
                .is_none()
        );
        assert_eq!(
            schema("compute.mount")["required"],
            json!(["computer", "mountpoint"])
        );
        assert_eq!(schema("compute.delete")["required"], json!(["computer"]));
        assert_eq!(
            schema("compute.create")["properties"]["runtime"]["enum"],
            json!(["gvisor", "firecracker"])
        );
        assert!(
            schema("compute.list")["properties"]
                .get("runtime")
                .is_none()
        );
        for field in ["cpu_request_millis", "memory_request_bytes"] {
            assert_eq!(schema("compute.create")["properties"][field]["minimum"], 1);
            assert!(schema("compute.list")["properties"].get(field).is_none());
            assert_eq!(
                schema("compute.provider_add")["properties"]["sandbox_host"]["properties"][field]["minimum"],
                1
            );
        }
        for disk in [
            &schema("compute.create")["properties"]["disk_bytes"],
            &schema("compute.provider_add")["properties"]["sandbox_host"]["properties"]["disk_bytes"],
        ] {
            assert_eq!(disk["minimum"], 1073741824u64);
            assert_eq!(disk["maximum"], i64::MAX as u64);
            assert_eq!(disk["multipleOf"], 4096);
        }
        assert!(
            schema("compute.list")["properties"]
                .get("disk_bytes")
                .is_none()
        );
        assert!(
            specs
                .iter()
                .find(|spec| spec.name == "compute.create")
                .unwrap()
                .description
                .contains("disk_bytes")
        );
        assert!(!specs.iter().any(|spec| {
            spec.description
                .contains("Memory suspension is unsupported")
        }));
    }

    #[tokio::test]
    async fn forked_methods_act_for_their_own_agent() {
        let directory = tempfile::tempdir().unwrap();
        let compute = Arc::new(super::super::sandbox_host_tests::tool(directory.path()));
        let registry = Registry::new();
        compute.register(&registry).unwrap();
        let context = ToolCtx {
            cwd: directory.path().into(),
        };
        let list = registry
            .get("compute.list")
            .unwrap()
            .fork_for_agent("worker")
            .unwrap();
        let ToolOut::Done(done) = list.run(json!({}), &context).await else {
            panic!("list settles immediately")
        };
        assert!(!done.is_error, "{}", done.text);
        let listed: Value = serde_json::from_str(&done.text).unwrap();
        assert_eq!(listed["computers"][0]["id"], "local");
        assert_eq!(listed["computers"][0]["attached"], true);
        assert_eq!(listed["computers"][0]["agents"], json!(["root", "worker"]));
        let attach = registry
            .get("compute.attach")
            .unwrap()
            .fork_for_agent("worker")
            .unwrap();
        let ToolOut::Done(done) = attach.run(json!({"computer":"missing"}), &context).await else {
            panic!("a refused attach settles immediately")
        };
        assert!(
            done.is_error && done.text.contains("unknown computer"),
            "{}",
            done.text
        );
        assert_eq!(compute.catalog.agent("worker").target(), "local");
    }

    #[tokio::test]
    async fn methods_cannot_override_their_action_even_without_nested_validation() {
        let directory = tempfile::tempdir().unwrap();
        let compute = Arc::new(super::super::sandbox_host_tests::tool(directory.path()));
        let method = Method {
            compute: compute.clone(),
            action: "list".into(),
            agent: compute.catalog.root(),
        };
        let context = ToolCtx {
            cwd: directory.path().into(),
        };
        for arguments in [json!({"action":"detach"}), json!(null)] {
            let ToolOut::Done(done) = method.run(arguments, &context).await else {
                panic!("invalid arguments should fail immediately")
            };
            assert!(done.is_error);
            assert_eq!(compute.catalog.root().target(), "local");
        }
    }
}
