# Formal audit: configuration runtime, tool registry, MCP

Part of the correctness initiative ([#95](https://github.com/birdayz/bruh/issues/95)). Advisory: no code or spec of bruh was changed.

- Code audited: `origin/main` at `05f323f7` (line numbers below are of that commit).
- Specs: `docs/specs/configuration.md`, `docs/specs/tools.md`, `docs/specs/mcp.md`.
- Proofs: `proofs/Bruh/Config.lean` and `proofs/Bruh/Config/*.lean`, namespace `Bruh.Config.*`, about 3,700 lines. Lean 4.37.1 (`proofs/lean-toolchain`), core Lean only, no Mathlib, no dependencies. The scaffold (`lakefile.toml`, `lean-toolchain`, `lake-manifest.json`, `.gitignore`) is byte-identical with the other auditors'.
- Check: `cd proofs && lake build`. It builds clean, with no `sorry`. `Bruh/Config.lean` prints the axioms of 43 headline theorems: only `propext`, `Classical.choice` and `Quot.sound`.
- Reproductions against the code: `audit/config/repro/` (a crate outside the workspace that drives the unmodified crates), results in `audit/config/repro/RESULTS.txt`. 13 external tests and 1 in-crate test; every one passes, which means every bug below is present.

## 1. Verdict per property

| Property | Verdict | Where |
|---|---|---|
| An operation runs under exactly one generation (per component) | **proved** | `Managed.pin_gets_current`, `Managed.lease_generation_stable`, `Managed.lease_count_exact` |
| ... and one consistent view across everything a request reads | **refuted** | F3 (two snapshots in the compaction request), F4 (read cap is a process global). Not claimed by the spec across sections (section 7) |
| A retired generation is not used after its leases end | **proved** for drain | `Managed.drain_no_use_after_cleanup`, `Managed.no_new_lease_on_retired`, `Managed.cleanup_at_most_once` |
| ... under revoke | reachable by design | `Managed.revoke_use_after_cleanup_reachable` (no managed component uses revoke today) |
| A retired generation is eventually released (no leak) | **proved** under two stated fairness assumptions | `Managed.Exec.retired_eventually_cleaned`, `Managed.Exec.closed_all_eventually_cleaned`, `Managed.generation_accounted`, `Drained.no_lost_wakeup`, `Drained.rank_decreases` |
| A rejected edit never partially applies: hub | **proved** | `Hub.rejected_candidate_is_noop`, `Hub.revision_tracks_value`, `Hub.current_always_valid` |
| ... managed section | **proved** | `Runtime.failure_keeps_generation`, `Runtime.publish_only_current` |
| ... bruh's own file writers | **proved** | `Writers.refused_edit_is_noop` |
| ... a tool publication in one registry | **proved** | `Tools.name_has_one_owner` (rejection is the absence of a transition; all checks precede the first mutation, `tool.rs:2412-2422`) |
| ... an MCP publication across the registries of a host | **refuted**, reproduced | F1 |
| Concurrent edits converge: hub to the source | **proved** (safety and bounded progress) | `Hub.quiescent_matches_source`, `Hub.driver_rank_decreases`, `Hub.quiescent_or_enabled`, `Hub.settle_is_causal` |
| ... managed section to the hub | **proved** | `Runtime.quiescent_current`, `Runtime.task_run_bounded`, `Runtime.quiescent_or_enabled`, `Runtime.settle_sound` |
| ... bruh's own writers among themselves | **proved** | `Writers.locked_edit_applies_to_latest` |
| ... against a program that does not take the lock | refuted, inherent | `Writers.external_edit_can_be_lost` |
| ... provider registry | **proved** to converge; a superseded build is published on the way: **refuted**, reproduced | `Providers.quiescent_converged`; F8 |
| ... MCP desired state to running state | **unproven** (only safety is modelled); two non-converging cases reproduced | F1 (endless retry), F9 (stuck after a panic) |
| Tool snapshot per request is consistent: model step | **proved** | `Tools.calls_resolve_against_advertised`; `agent.rs:1827-1840, 2077, 2467`, `execution.rs:656` |
| ... catalog well-formed | **proved** | `Tools.name_has_one_owner`, `Tools.closed_source_stays_closed`, `Tools.no_stranded_tool`, `Tools.advertised_iff_direct_callable`, `Tools.coordinator_never_nested`, `Tools.selection_filters_every_publication` |
| ... compaction request | **refuted**, reproduced | F3 |
| ... child agents follow the host's MCP catalog | **refuted**, reproduced | F7 |
| A revoked MCP server can't serve calls afterwards: reconciler | **proved** (one registry per reconciler) | `Mcp.removal_fences`, `Mcp.revoked_connection_never_published`, `Mcp.published_is_current`, `Mcp.publish_requires_unfenced` |
| ... per mount of a shared hub | **refuted**, reproduced (revoked tools stay advertised; calls fail as data) | F1; holds without collisions: `Mcp.Mounts.without_collision_mounts_agree` |
| ... at the level of one call | **proved** for calls admitted after revocation; the strict reading is refuted | `Mcp.Call.no_admission_after_revoke`, `Mcp.Call.sends_after_revoke_bounded`; F10 |
| No subprocess orphans: the reconciler never drops a connection | **proved** | `Mcp.connection_owned_or_closing`, `Mcp.at_most_one_live_connection`, `Mcp.one_setup_per_generation`, `Mcp.stopped_all_connections_closing`, `Mcp.stays_stopped` |
| ... `close()` leaves no process of the group | **refuted**, reproduced | F2 |

## 2. Findings

Severity is my estimate. "Reproduced" names the test in `audit/config/repro/tests/`.

### F1. MCP publication is not all-or-nothing across mounts; one conversation takes a server down for all (high) — [#99](https://github.com/birdayz/bruh/issues/99)

`Source::set` (`crates/mcp/src/shared.rs:160-171`) stores the new set in the hub (line 169), then `publish_all` (201-229) publishes it into every mount and returns the *first* `DuplicateName` while the other mounts keep what they were given. The reconciler takes the `Err` as the failure of the generation:

- at setup (`crates/mcp/src/lib.rs:1285, 1363-1380`): revoke the connection, DEGRADED, retry;
- at a later catalog (`lib.rs:768-778` then `1484-1534`): revoke the healthy connection for everyone, empty the source, retry.

Trace (`Mcp.Mounts.collision_leaves_revoked_tools_published`): a conversation whose registry owns a name of the server's catalog is mounted (ignored, `shared.rs:132-136`); a setup returns connection `c`; registry A receives `c`'s tools; registry B refuses; `set` returns the rejection; `finish` revokes `c`. Now A advertises tools bound to a revoked connection, the hub holds them too (a registry mounted later receives them), and the generation retries forever, starting and killing a server process every 250 ms to 30 s.

Reproduced: `mcp_mounts.rs`, three tests: `one_colliding_mount_fails_the_generation_and_leaves_revoked_tools_published`, `a_later_colliding_mount_takes_a_ready_server_down_at_its_next_catalog` (a READY server is revoked at its next `list_changed` or TTL rediscovery because a conversation opened later collides), `a_registry_mounted_after_the_rejection_receives_the_revoked_tools`.

How a registry comes to own such a name: every conversation registers dotted native names (`agents.spawn`, `agents.list`, `panel.set`, ... `crates/agents/src/script.rs:34-42`, `panel.rs:19-25`), some only in some conversations (secrets, elicitation, speech, desktop, widgets, session plugins); MCP server ids are not checked against them.

Contradicts `mcp.md` ("never publishes a partial catalog"), `tools.md` ("A publication is all-or-nothing") and the comment at `shared.rs:133-134` ("keeps the server out of this registry only").

Minimal fix: a mount's `DuplicateName` stays local to that mount. In `publish_all`, drop that mount's source for the server and report a per-mount diagnostic; do not return it from `Source::set` unless no mount accepted. Never leave `Published.tools` holding a set the caller is told has failed.

### F7. A child agent's MCP tools fail forever after the server reconnects (high) — [#104](https://github.com/birdayz/bruh/issues/104)

`tools_for` (`crates/agents/src/lib.rs:1761-1832`) builds a child's registry by copying the creator's snapshot once, each tool as a constant one-tool source. The child is not mounted on the MCP hub, so it keeps the executors of the connection that existed at that moment. Any reconnect replaces the connection for the creator only.

Reproduced with the real path (`child_agent_mcp.rs`: `Reconciler` + `StdioConnector` + a real server process + `Agents::create`): before, root and child reach server pid P1; the server is killed and the reconciler reconnects; after, the root reaches P2, the child still advertises the tool and every call returns `MCP server was removed or reconfigured`, also after `Registry::refresh()` and a new snapshot. A child created afterwards works.

What reconnects: a server crash, one call timing out (`stdio.rs:499-507` revokes), a failed `list_changed` refresh, a dropped legacy SSE stream or HTTP session, an edit of that server's configuration, Reconnect/Authenticate. The same cause means a child never sees a tool added later, a server added later, or a later flip of `featureflags.tools_mcp_only`.

Minimal fix: do not copy MCP bindings (`Tool::mcp_origin().is_some()`, `tool.rs:1920`) into the child; give the child's registry its own `Mount` of the host's hub (with the child's selection applied through `retain`).

### F2. Normal close of a stdio server can leave a grandchild running (medium) — [#100](https://github.com/birdayz/bruh/issues/100)

`Session::terminate` (`crates/mcp/src/stdio.rs:688-731`) sends `SIGTERM` to the group, waits up to two seconds for the *direct child*, and sends `SIGKILL` to the group only if that wait times out (701-714). A member of the group that ignores `SIGTERM`, or is slower than the leader, survives when the leader exits in time. The MCP group is not registered with `bruh_core::process::Scope` either, so the process-wide teardown (`crates/core/src/process.rs:321-401`, which waits for *groups*) does not catch it.

Reproduced: `mcp_orphan.rs` (the fixture of `lib.rs:2885` with a worker that ignores `SIGTERM`): after hot removal and `Reconciler::close()` returned, the leader is reaped and the worker is alive and reparented.

Minimal fix: decide on the group, not on the leader. The shortest form is to adopt the server's group with `bruh_core::process::Group::adopt` (`process.rs:530`) and end it with `Group::terminate` (`process.rs:601-606`), which waits for every member and kills what is left. That also puts MCP servers under the root scope, whose `kill_all`, watchdog and crash reaper do not reach them today (audit-lifecycle's `Bruh.Lifecycle.Process.no_group_outlives_teardown` is the group-level guarantee they would inherit). Without the adoption: after the grace period send `SIGKILL` to the group unless the group is gone, and do it before reaping the leader (a zombie leader keeps the group id reserved; `exit_watch`, `stdio.rs:288-312`, already gives exit readiness without reaping).

### F6. Any edit of the `compaction` section drops the chunked engine's resumable checkpoint (low to medium) — [#105](https://github.com/birdayz/bruh/issues/105)

The section is one managed value (`crates/cli/src/configuration.rs:36-45`); the engine is a field of the `Instance` (`crates/core/src/compaction.rs:279-282`) and `build` makes a new one (593-604). Since #92 the triggers live in the same section.

Reproduced (`compaction_reload.rs`): through the real registration on a real hub and runtime, an unrelated edit keeps the `Instance`; `trigger_percent` 80 to 70 alone replaces it; adding an override for a provider the conversation does not use replaces it again. Cost at engine level: a chunked compaction that failed on its fourth request ("compaction stopped after 195479 of 540183 transcript bytes; retry to resume") needs 6 more summary requests on the same engine and 9 on a fresh one. No history is lost; requests are repeated and "retry to resume" does not hold across an edit.

Minimal fix: keep the engine while `(engine, structured_output)` is unchanged and publish triggers as data read per step; or say in the spec that any edit of the section resets the checkpoint.

### F5. The root and every child agent of a conversation share one compactor engine (low; spec and code disagree) — [#105](https://github.com/birdayz/bruh/issues/105)

The same `Managed<compaction::Instance>` goes to the root and to the factory of every child (`crates/cli/src/daemon.rs:719, 754`, `crates/cli/src/lib.rs:1662, 1686`, `crates/cli/src/agents.rs:120, 144`). `configuration.md` says "Each agent owns its own managed compactor generations".

Effect reproduced (`shared_compactor.rs`): two agents holding clones of one handle serialize on the engine mutex (`compaction.rs:323, 559-564`); the second compaction does not start until the first has finished. One agent's multi-request summary (up to 300 s per request) stalls every other agent of the conversation that needs to compact, and with `engine: chunked` they overwrite each other's checkpoint (`compaction.rs:797-807`).

### F3. The compaction request is built from two catalog snapshots (low) — [#105](https://github.com/birdayz/bruh/issues/105)

`crates/core/src/agent.rs:1528` takes one snapshot for the system prompt and `:1530` another for the tools. The model step takes one (`:1827`, used at `:1837-1839`).

Reproduced deterministically (`torn_compaction_request.rs`): with `tools.mode` changing between the two calls, `Agent::compact` hands the compactor a prefix with the system prompt of script mode and the tools of standard mode. The reload is injected through `ToolPolicy::apply`, which the registry calls inside every snapshot (`tool.rs:2491-2495`), the very point where the section task can publish. Effect: an inconsistent summary request and a prompt-cache miss.

Minimal fix: take one snapshot, as at `agent.rs:1827-1839`.

### F4. `tools.read_max_bytes` is a process global written by every snapshot (low) — [#106](https://github.com/birdayz/bruh/issues/106)

`crates/core/src/tools/read.rs:18-27` holds one atomic; `ToolSettings::apply` writes it (`tool.rs:2059-2061`) each time any registry takes a snapshot (`tool.rs:2491-2495, 2574-2578`). It is not part of the snapshot.

Reproduced (`read_cap_global.rs`): conversation A pins a step and reads 1,000 bytes; conversation B's handle publishes 100,000 and B takes a snapshot; A's same pinned executor now returns 51,000 bytes. Then A, still on the old generation, takes its next snapshot and B's step in flight falls back to 1,000.

Minimal fix: carry the cap in `BuiltinSettings` and configure `Read` the way `edit` and `write` are configured (`tool.rs:2685-2705`).

### F8. The provider reconciler publishes a build the hub has overtaken (low) — [#113](https://github.com/birdayz/bruh/issues/113)

`LiveProviders::follow` (`crates/cli/src/configuration/providers/live.rs:123-168`) publishes right after the build (150-152) without comparing against the hub's current snapshot, unlike a managed section (`runtime.rs:209-218`).

Reproduced in-crate (`repro/in-crate/cli_daemon_tests_providers.rs`, appended to `crates/cli/src/daemon/tests/providers.rs` in a throwaway worktree because the type is `pub(crate)`): revision 2 adds an instance whose factory is slow; revision 3, accepted meanwhile, removes it; when the first build finishes the registry offers the instance although the hub's revision 3 does not have it, until the next build completes. Model: `Providers.superseded_build_is_published`. It converges (`Providers.quiescent_converged`).

Minimal fix: before `publish`, skip a staged set whose `providers` section is no longer `config.current()`'s; the loop then builds the current one.

### F9. A setup task that panics leaves the server APPLYING forever (low) — [#113](https://github.com/birdayz/bruh/issues/113)

The drive loop handles only `Some(Ok(finished))` from `setups.join_next()` (`crates/mcp/src/lib.rs:840-852`). A panic in a connector loses the `Finished`: the entry keeps `setup: Some(..)`, no retry is scheduled, and `Reconciler::settle` (661-676), which a one-shot run awaits before its first model step, never returns.

Reproduced: `mcp_setup_panic.rs`. In the model this is the assumption that every setup task returns (section 6).

Minimal fix: make the spawned future total (catch the panic and return `Finished { result: Err(..) }`), so the ordinary failure path retries.

### F10. A call admitted just before revocation can still be handed to the server (informational)

`StdioConnection::call` checks `closed` (`crates/mcp/src/stdio.rs:458, 472`) and then hands the request to the SDK (`:482`); `revoke` sets `closed` (`:539`). `Mcp.Call.send_after_revoke_reachable` is the trace admit, revoke, send. What holds: no call is admitted after revocation, and at most the calls in flight at that instant can still be sent (`Mcp.Call.no_admission_after_revoke`, `Mcp.Call.sends_after_revoke_bounded`). Not reproduced (a race of a few instructions); the spec sentence should say "an invocation that starts after removal".

### Observations

- **O1. `Runtime::close` waits for every lease on a drain-retired component**, which today is all five managed components (`crates/cli/src/configuration.rs:36-88`); a revoke-retired one would be cleaned up at once (`crates/config/src/runtime.rs:505-509`). `crates/config/src/runtime.rs:245-248` joins the drain of every retired generation, the closing one included, also for `Values` components whose hook does nothing. Reproduced (`runtime_close_and_writers.rs`). Shutdown therefore depends on every operation ending first; this is the `LeasesReleased` assumption of section 6, and the order `SessionResources::close` relies on (`crates/cli/src/daemon.rs:1219-1233`). From audit-lifecycle: a lease held by a turn is dropped before resources close on every close path; a lease held by an operation future (a script holds `Lease<script::Limits>` for its whole run, `crates/script/src/lib.rs:294-297`) is dropped only once the aborted task is, and `Tasks::shutdown` waits for that no longer than `GRACE` (`crates/core/src/task.rs:1591`) before `SessionAgent::close` calls `resources.close()` with no deadline of its own (`crates/web/src/runtime.rs:29-44`). A worker that never yields then hangs the close. Advice: put `resources.close()` under a deadline there.
- **O2. The writers check different things.** `update_mcp_server` and `save_mcp_settings` validate as the hub would (`crates/config/src/schema.rs:1494, 1539, 1553-1561`); `save_mcp_enabled` (1446-1467) and `save_selection` (1426-1444) only parse. With a file the hub already rejects for an unrelated reason the toggle is written, reported as done and has no live effect, while the full edit is refused. Reproduced (same file). No partial application; an inconsistency in what the user is told.
- **O3. The stdio monitor reports before it revokes.** `stdio.rs:231-234, 244-247, 252-255` set the health value and then call `revoke`, the reverse of the `Connection` contract (`lib.rs:78-80`) and of the two other call sites (`stdio.rs:277-278, 505-506`). Harmless by `Mcp.publish_requires_unfenced` plus the reconciler's own revoke, but a queued catalog can be published for an instant from a dead process.
- **O4. Recovered calls are routed through the catalog at recovery time** (`agent.rs:1147-1150, 1712-1717`), not the one that was advertised, which no longer exists. A tool the catalog does not know yet (a host's MCP server still connecting) is classed effectful (`tool.rs:2229-2233`), the safe direction. Passed to audit-durable.
- **O5. Health and catalogs.** A TTL rediscovery waiter is told `Ok` once its catalog was acknowledged, whether or not it was published (`lib.rs:779, 1336-1340`); the connection is being torn down in those cases.

## 3. What is proved, by module

Every definition that models code carries a doc comment citing it (`Models crates/...:LINE`); the abstraction is stated at the top of each file.

| Module | Code | State and steps | Theorems |
|---|---|---|---|
| `Managed` | `core/src/managed.rs`; `config/src/runtime.rs:498-511` | slot, per-generation counter, leases as linear tokens; `pin`, `release`, `replace`, `close`, `cleanup` | `lease_count_exact`, `pin_gets_current`, `lease_generation_stable`, `retired_mono`, `cleaned_mono`, `retired_count_nonincreasing`, `no_new_lease_on_retired`, `drain_no_use_after_cleanup`, `revoke_use_after_cleanup_reachable`, `closed_no_pin`, `generation_accounted`, `cleanup_at_most_once`; on infinite executions: `Exec.retired_eventually_unleased`, `Exec.retired_eventually_cleaned`, `Exec.closed_all_eventually_cleaned` |
| `Drained` | `core/src/managed.rs:45-66` | counter, pending `notify_waiters`, the waiter's program counter; decrement and notify are separate steps | `done_only_at_zero`, `no_lost_wakeup`, `rank_decreases` |
| `Runtime` | `config/src/runtime.rs:153-252, 395-461`; `config/src/hub.rs:405-416` | hub section, `desired` watch, task locals, slot, `Applied`; `accept`, `forward`, three `observe*`, three `built*` | `publish_only_current`, `failure_keeps_generation`, `same_settings_not_rebuilt`, `revert_clears_failure`, `quiescent_current`, `settle_sound`, `ack_error_is_failure`, `task_rank_decreases`, `quiescent_or_enabled`, `task_run_bounded` |
| `Hub` | `config/src/hub.rs:206-417`; `config/src/file.rs:97-205` | source, invalidation edge, driver phase, `dirty`, accepted snapshot, settle waiter | `current_always_valid`, `revision_tracks_value`, `rejected_candidate_is_noop`, `quiescent_matches_source`, `settle_is_causal`, `driver_rank_decreases`, `quiescent_or_enabled` |
| `Writers` | `config/src/schema.rs:1426-1774, 2429-2446` | file, lock holder, the holder's read | `locked_edit_applies_to_latest`, `refused_edit_is_noop`, `external_edit_can_be_lost` |
| `Providers` | `cli/src/configuration/providers/live.rs:123-168` | hub section, applied section, build in flight, remembered failure | `quiescent_converged`, `failed_build_keeps_applied`, `superseded_build_is_published` |
| `Tools` | `core/src/tool.rs:2343-2820`; `core/src/agent.rs:1824-1840, 2077, 2467`; `core/src/execution.rs:656-664` | exposure as a pure function of a snapshot; sources with `register`, `set`, `close`, `retain`, `include`; the loop's pinned snapshot | `coordinator_never_nested`, `non_nestable_never_nested`, `advertised_iff_direct_callable`, `no_coordinator_fallback`, `carrier_advertised`, `no_stranded_tool`, `name_has_one_owner`, `closed_source_stays_closed`, `next_mono`, `selection_filters_every_publication`, `publication_keeps_selection`, `calls_resolve_against_advertised` |
| `Mcp` | `mcp/src/lib.rs:690-1534`; `mcp/src/shared.rs`; `mcp/src/stdio.rs:457-558` | one server id: generation, entry flags, in-flight setups and timers per generation, connections with fence and cleanup, what is published; 17 steps | `connection_owned_or_closing`, `at_most_one_live_connection`, `published_is_current`, `revoked_connection_never_published`, `publish_requires_unfenced`, `removal_fences`, `one_setup_per_generation`, `setup_excludes_connection`, `stopped_all_connections_closing`, `stays_stopped`; `Mounts.collision_leaves_revoked_tools_published`, `Mounts.without_collision_mounts_agree`; `Call.no_admission_after_revoke`, `Call.sends_after_revoke_bounded`, `Call.send_after_revoke_reachable` |

Two results are worth a sentence because the code depends on them without saying so:

- `finish` overwrites `entry.connection` and `entry.health` without looking at the old values (`lib.rs:1298, 1347`), the authorization path overwrites `entry.retry` (`lib.rs:1407`), and `retry_generation` starts a setup without looking at `entry.setup` or `entry.connection` (`lib.rs:1132-1143`). Each would leak a connection, a task or a second setup if the old value were live. `Mcp.one_setup_per_generation` and the invariant behind it (`Inv.flags`, `Inv.retries_cur`) show they never are.
- The lease counter is touched with three different memory orderings (`managed.rs:33, 47, 61`). The proofs need only that `pin` holds the slot's read lock while `replace`/`close` hold its write lock, and that `Notified` receives a `notify_waiters` issued after it was created.

## 4. Spec and code disagree: which should change

| # | Spec says | Code does | Change |
|---|---|---|---|
| D1 | `mcp.md`: "never publishes a partial catalog"; `tools.md`: "A publication is all-or-nothing" | partial across mounts (F1) | **code** |
| D2 | `mcp.md` Process ownership: "terminates the whole Unix process group, waits up to two seconds, escalates to `SIGKILL`, and reaps the direct child" | escalates only if the direct child is still alive (F2) | **code**; then word the spec as "no process of the group is left" |
| D3 | `mcp.md`: "A conversation mounts the host's sources ... and follows later publications, exposure changes and revocations"; `tools.md`: a child's catalog copies its parent's sources | child agents hold a one-off copy and never follow (F7) | **code**; then state in both specs that a child's MCP tools follow the host like the root's |
| D4 | `configuration.md`: "Each agent owns its own managed compactor generations" | one engine per conversation (F5) | **code** (decided, #105): each agent owns its engine, built from the configuration it pins; the spec sentence is reworded to match (section 5) |
| D5 | `configuration.md`: "Engine changes discard its private resumable state only when that generation retires" | any edit of the section does (F6) | **code** (decided, #105): keep the engine while engine kind and output policy are unchanged; the spec sentence is reworded to match (section 5) |
| D6 | `tools.md` Request boundary: one immutable snapshot per model step | the compaction request uses two (F3) | **code**; add to the spec that an auxiliary request carrying the conversation prefix uses one snapshot |
| D7 | `configuration.md`: `tools.read_max_bytes` "is published with the exposure policy and taken up at the same next model-step snapshot" | process global, any registry's snapshot (F4) | **code** |
| D8 | `configuration.md` Generations: "A superseded candidate is retired, never published"; providers: "only the reconciler publishes" | the provider reconciler publishes a superseded build (F8) | **code** (one comparison), or spec: say that provider builds are published in acceptance order |
| D9 | `mcp.md`: a one-shot "waits for the initially configured generations' bounded first setup attempt" | unbounded after a panic (F9) | **code** |
| D10 | `mcp.md`: "invoking one returns tool-failure data instead of reaching the removed subprocess" | true for calls that start after removal (F10) | **spec** wording |
| D11 | `Connection` doc (`lib.rs:78-80`): revoke before reporting loss | the stdio monitor reports first (O3) | **code** (swap two statements) |
| D12 | `tools.md`: "Calls from its response resolve against the snapshot that was advertised" | recovered calls use the catalog at recovery (O4) | **spec**: say so |

## 5. Proposed spec changes

Draft text, to be placed as indicated. Each guarantee names its theorem; the path is `proofs/Bruh/Config/<Module>.lean`. Sentences marked *(after the fix)* state what the code should guarantee once the finding is fixed; until then the theorem named is the weaker or the refuting one.

### `docs/specs/configuration.md`, new section "Guarantees" after "Generations"

> These are proved for abstract models of the code in `proofs/Bruh/Config/`. A model keeps the values and steps that matter and names the code it stands for; what it leaves out is listed at the top of each file.
>
> **Acceptance.** The accepted snapshot has always loaded and passed validation (`Hub.current_always_valid`). A candidate that fails either has no effect on the accepted value or its revision (`Hub.rejected_candidate_is_noop`). A revision changes exactly when the accepted value does (`Hub.revision_tracks_value`). Model: a load reads the whole source at one instant; validation is a predicate.
>
> **Convergence.** When the hub is at rest, with no load in flight and no invalidation queued, the last content it examined is the source's present content, and if that content is valid it is the accepted snapshot (`Hub.quiescent_matches_source`). With no further writes the driver comes to rest within nine of its own steps (`Hub.driver_rank_decreases`, `Hub.quiescent_or_enabled`). This assumes the loader reports an invalidation after every change of the source.
>
> **Settle.** `ConfigHandle::settle` returns only after a read of the source that began after the hub received the request, so every write completed before the call has been accepted or rejected (`Hub.settle_is_causal`). `Runtime::settle` returning `Ok` for revision `r` means each managed slot holds a generation built from this section in an accepted revision no older than `r` (`Runtime.settle_sound`).
>
> **Publication.** A managed slot only receives a generation built from the section of the hub's current snapshot at the instant of the swap: an obsolete build is never published (`Runtime.publish_only_current`). A failed construction leaves the slot as it was (`Runtime.failure_keeps_generation`). Settings that failed are not built again until the section changes (`Runtime.same_settings_not_rebuilt`), and returning to the active settings clears the failure without a build (`Runtime.revert_clears_failure`). At rest the slot reflects the latest accepted section, or exactly that section is recorded as failed (`Runtime.quiescent_current`); the runtime comes to rest within seven of its own steps (`Runtime.task_run_bounded`, `Runtime.quiescent_or_enabled`).
>
> **Leases.** `pin` returns the generation current at that instant, and a lease refers to that generation until it is dropped (`Managed.pin_gets_current`, `Managed.lease_generation_stable`). The lease counter equals the number of live leases (`Managed.lease_count_exact`). A retired generation gains no lease (`Managed.no_new_lease_on_retired`). Under drain retirement the cleanup hook never runs while a lease exists and runs at most once (`Managed.drain_no_use_after_cleanup`, `Managed.cleanup_at_most_once`). Under revoke retirement it may run with leases outstanding (`Managed.revoke_use_after_cleanup_reachable`); such a component fences its own use.
>
> **No leaked generation.** Every generation is the current one or has been retired (`Managed.generation_accounted`). If every lease is eventually dropped, every retired generation is eventually cleaned up, and after close every generation is (`Managed.Exec.retired_eventually_cleaned`, `Managed.Exec.closed_all_eventually_cleaned`). The wait for the last lease cannot miss its wakeup (`Drained.no_lost_wakeup`, `Drained.rank_decreases`). It follows that closing a runtime returns only once every lease on a drain-retired component has been dropped; a revoke-retired one is cleaned up at once.
>
> **Not guaranteed.** Sections are applied independently. Two handles pinned by one operation may come from different accepted revisions, and an accepted snapshot whose construction fails in one section is applied in the others.

### `docs/specs/configuration.md`, "Provider settings", after "Provider definitions are reconciled live."

> The registry converges: once the reconciler has seen the hub's current `providers` section and is not building, the instances are built from that section, or exactly that section is recorded as failed and the previous instances remain (`Providers.quiescent_converged`, `Providers.failed_build_keeps_applied`). *(after the fix of F8)* A build the hub has overtaken is not published. *(today)* It is published until the next build completes (`Providers.superseded_build_is_published`).

### `docs/specs/configuration.md`, "Application wiring", new paragraph

> bruh's own edits of the configuration file take an advisory lock, read the file at the write point, and replace it by rename. An edit made under the lock applies to the content at that moment, so concurrent edits by bruh serialize and none is lost; a refused edit writes nothing (`Writers.locked_edit_applies_to_latest`, `Writers.refused_edit_is_noop`). The lock does not bind other programs: a save by an editor between a writer's read and its rename is overwritten (`Writers.external_edit_can_be_lost`).

### `docs/specs/configuration.md`, "Generations": the compaction sentences, for the fixed behaviour

F5 and F6 are to be fixed in code ([#105](https://github.com/birdayz/bruh/issues/105)). This text states the behaviour after both fixes and must land with them, not before. Today one engine serves every agent of a conversation and any edit of the section replaces it (`repro/tests/shared_compactor.rs`, `repro/tests/compaction_reload.rs`).

It replaces, in the paragraph that begins "Reload changes publication, never conversation history", the sentences from "The application factory chooses the engine" up to and including "Engine changes discard its private resumable state only when that generation retires.":

> *(depends on the fixes of F5 and F6)* The `compaction` section is published as one managed value: the triggers and their overrides, the engine kind, and the engine's output policy. Automatic and manual dispatch pin that value once per operation, so the trigger that decides and the engine kind and output policy that compact come from one generation (`Managed.pin_gets_current`, `Managed.lease_generation_stable`), and a multi-request compaction keeps them until it completes or is cancelled.
>
> The engine is not part of the managed value. Each agent owns its engine, built for the engine kind and output policy it last pinned. Agents never share an engine: one agent's compaction neither waits for another's nor touches its resumable state.
>
> An agent replaces its engine, and with it the engine's private resumable state, only when the engine kind or the output policy it pins differs from the one its engine was built for. It does so when it next starts a compaction, never during one. A change of a trigger or of an override alone publishes a new generation and keeps every engine and its resumable state: a compaction that stopped part-way resumes after such an edit.

And in "Application wiring", replacing "Each agent owns its own managed compactor generations; separate sessions never share resumable checkpoints.":

> *(depends on the fix of F5)* The agents of a conversation share its managed `compaction` value and each owns its engine. Separate agents, and separate sessions, never share an engine or a resumable checkpoint.

What the fix has to keep for the proofs to carry over: the managed value stays a pure value with drain retirement and no cleanup, so `Bruh.Config.Managed` and `Bruh.Config.Runtime` apply to it unchanged. Engine state moves out of the slot, so generation retirement no longer decides when it is discarded; the rule above does, and it is a property of the agent, to be tested there (the two reproductions turn into its regression tests: `shared_compactor.rs` must see the second compaction start while the first runs, `compaction_reload.rs` must see the same number of summary requests after a trigger edit as without one).

And for `tools.read_max_bytes` *(after the fix of F4)*: "It is part of the catalog snapshot: a read uses the cap of the snapshot its call was routed through."

### `docs/specs/tools.md`, end of "Publication"

> **Guarantees** (`proofs/Bruh/Config/Tools.lean`). No two live sources publish the same model-visible name, so a snapshot maps each name to one definition and one executor (`Tools.name_has_one_owner`). A closed source never publishes again and its identifier is not reused (`Tools.closed_source_stays_closed`). A name the selection does not keep is in no catalog, whatever is published later (`Tools.selection_filters_every_publication`). A rejected publication is not a transition of the model: the code makes every check before its first change.

### `docs/specs/tools.md`, end of "Exposure"

> **Guarantees.** A coordinator is never nested, nor is an executor that refuses nesting (`Tools.coordinator_never_nested`, `Tools.non_nestable_never_nested`). Every tool of a snapshot is advertised to the provider, or nested under a coordinator of the same snapshot that is advertised (`Tools.no_stranded_tool`). A tool is advertised exactly when a direct call reaches it (`Tools.advertised_iff_direct_callable`); with no carrying coordinator every tool is advertised (`Tools.no_coordinator_fallback`). Model: exposure is a pure function of a snapshot's entries.

### `docs/specs/tools.md`, end of "Request boundary"

> **Guarantee.** Every call of a model step, direct or nested, is routed through the snapshot whose specs were sent with that step's request, whatever is published meanwhile (`Tools.calls_resolve_against_advertised`). *(after the fix of F3)* An auxiliary request that carries the conversation prefix, such as a compaction summary, takes one snapshot for its system prompt and its tools. Calls recovered after a restart are routed through the catalog at recovery, since the advertised one no longer exists.

### `docs/specs/mcp.md`, end of "Reconciliation and revocation"

> **Guarantees** (`proofs/Bruh/Config/Mcp.lean`; model: one server id, a setup attempt ends in a connection or an error, a health report comes only from the entry's live health task).
>
> What a server's source publishes is the catalog of the current connection of the current generation, and that connection has not been handed to cleanup (`Mcp.published_is_current`). It was put there while the connection's fence was open (`Mcp.publish_requires_unfenced`). A connection the reconciler revoked is never published again (`Mcp.revoked_connection_never_published`). The step that removes a server leaves nothing published and its connection revoked with its close under way, before anything else runs (`Mcp.removal_fences`).
>
> A call that starts after revocation returns failure data without reaching the server; at most the calls already past their check at that instant can still be handed to it (`Mcp.Call.no_admission_after_revoke`, `Mcp.Call.sends_after_revoke_bounded`).
>
> *(after the fix of F1)* These hold in every registry a host mounts: a registry that refuses a catalog is left without that server and does not affect the others. *(today)* They hold in every mount only while no mount refuses a catalog the others accept (`Mcp.Mounts.without_collision_mounts_agree`, `Mcp.Mounts.collision_leaves_revoked_tools_published`).

### `docs/specs/mcp.md`, end of "Process ownership"

> **Guarantees.** At most one setup attempt carries the current generation (`Mcp.one_setup_per_generation`), so a finished setup never replaces a live connection. Every connection a connector ever handed back is the entry's current connection or has a close in progress, and at most one per server is not being closed (`Mcp.connection_owned_or_closing`, `Mcp.at_most_one_live_connection`). Once a reconciler has stopped, every connection has a close in progress and no entry appears again (`Mcp.stopped_all_connections_closing`, `Mcp.stays_stopped`).
>
> *(after the fix of F2)* A close leaves no process of the server's group: the group is signalled, and killed after the grace period unless it is gone, whether or not the direct child has exited. This part is a property of `Session::terminate` and is tested, not modelled.

### `docs/specs/mcp.md`, "One set of servers per host", new sentence *(after the fix of F7)*

> A child agent's registry mounts the host's sources like its conversation's does, narrowed to the child's tool selection; it follows reconnects, catalog changes and revocations.

## 6. Assumptions

Modelling:

- **Atomic steps.** Each step of a model is atomic. The code makes it so with a lock in every case used: the slot's `RwLock` (`managed.rs:29, 75, 81`), the hub's `current` mutex held through the check and swap (`runtime.rs:213-218`, `hub.rs:405-416`), the registry mutex (`tool.rs:2382, 2418, 2473, 2575`), the MCP hub mutex (`shared.rs:161, 191`) and the single-threaded drive loop (`lib.rs:740-897`). Atomics are treated as sequentially consistent.
- **`W` (watcher).** Every change of the configuration source is followed by an `Invalidated` edge (`file.rs:39`, the inotify and kqueue observers). The observers themselves are not modelled.
- **`Notify`.** A `Notified` future receives a `notify_waiters` issued after the future was created (tokio's documented behaviour; `managed.rs:58-60`).
- **`A-abort`.** An aborted health task that is suspended does not complete. The one abort of a health task whose generation continues (`lib.rs:1498-1500`) runs after that task returned or while it awaits the publication acknowledgement (`lib.rs:1336`). Stale retry timers are not assumed away; the model lets them fire and shows they are filtered.
- **Setups return.** Every setup task ends in `Ok` or `Err`. F9 is what happens when one panics.
- **`Tool::configure` keeps names** (`tool.rs:2685-2694` replaces an entry under its old key).
- **Linear leases.** `Lease` is not `Clone` and its `Drop` decrements once (`managed.rs:38, 45-51`). A value copied out of a lease (`*self.retry.pin()?`, `agent.rs:1533, 1841`) is a copy, not a use of the generation.

Fairness, for the liveness theorems only:

- **`LeasesReleased`**: every lease is eventually dropped, that is, every operation that pinned a generation ends. audit-lifecycle discharges it for leases held by a turn (the turn future is dropped before resources close) and, for leases held by an operation future, under its own assumption `F-drop` (an aborted tokio task is dropped in finite time): `Bruh.Lifecycle.Tasks.close_cancels_everything`, `workers_settle_after_close`. Leases held outside a turn or an operation are covered by neither audit.
- **`CleanupFair`**: the retirement job runs if it stays enabled (the section task keeps polling its `JoinSet`, `runtime.rs:183, 246`).
- Bounded-progress results (`Hub`, `Runtime`, `Drained`) assume weak fairness of the driver, the forwarder, the section task and the dropping thread, and that every construction ends (the 30 s deadline, `runtime.rs:16, 477-481`).

## 7. Not covered, or unproven

- **MCP liveness.** That a desired, enabled server is eventually READY or DEGRADED with a retry pending is not proved. F1 and F9 are two ways it fails.
- **`Session::terminate` and the HTTP teardown** are not modelled; F2 was found by reading and confirmed by test. The reconciler's ownership theorems stop at "a close job exists".
- **Elicitation.** The single slot per server and its exclusion of ordinary calls (`mcp.md`, `crates/mcp/src/elicitation.rs`) was not audited.
- **Catalog TTL and `list_changed`** (`lib.rs:1149-1212`, `catalog.rs`): the publication fence is modelled, the timing rules are not.
- **Cross-section consistency** is not provided by the code and not claimed by the spec; the proposed text says so.
- **The stored catalog equals `rebuild` of the sources** after every operation, including the ones that skip `rebuild` when nothing changed (`tool.rs:2384, 2405, 2738, 2526`): checked by reading, not proved.
- **Built-in reconfiguration** (`Tool::configure`), `inherit_exposure_policy`, OAuth, the output cap, the secrets wrappers and the SSH computer reconciler were read only as far as they touch the properties above.
- **One server id at a time.** Ids interact only through name collisions, which the reconciler model covers as a rejected publication and `Mounts` covers across registries.

## 8. Reproducing

```sh
# proofs
cd proofs && lake build            # prints the axioms of the headline theorems

# reproductions (a debug build of the dependent crates: about five minutes, 6 GB)
cd audit/config/repro && cp ../../../Cargo.lock . && cargo test --offline -- --nocapture --test-threads 1

# F8 needs bruh-cli internals: append audit/config/repro/in-crate/cli_daemon_tests_providers.rs
# to crates/cli/src/daemon/tests/providers.rs in a throwaway worktree, then
cargo test -p bruh-cli --lib -- audit_a_superseded_provider_build_is_published --nocapture
```

A passing test means the bug is present; each test says in its last assertion what a fix would change.

| Test file | Finding |
|---|---|
| `mcp_mounts.rs` (3 tests) | F1 |
| `mcp_orphan.rs` | F2 |
| `torn_compaction_request.rs` | F3 |
| `read_cap_global.rs` | F4 |
| `shared_compactor.rs` | F5 |
| `compaction_reload.rs` (2 tests) | F6 |
| `child_agent_mcp.rs` | F7 |
| `in-crate/cli_daemon_tests_providers.rs` | F8 |
| `mcp_setup_panic.rs` | F9 |
| `runtime_close_and_writers.rs` (2 tests) | O1, O2 |
