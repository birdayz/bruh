import Bruh.Config.Basic
import Bruh.Config.Managed
import Bruh.Config.Drained
import Bruh.Config.Runtime
import Bruh.Config.Hub
import Bruh.Config.Writers
import Bruh.Config.Providers
import Bruh.Config.Tools
import Bruh.Config.Mcp

/-!
# Configuration runtime, tool registry and MCP: index

One module per mechanism. Every definition that models code cites it as
`Models crates/...:LINE` (line numbers of `origin/main` at `05f323f7`).

| Module | Code | Headline theorems |
|---|---|---|
| `Managed` | `core/src/managed.rs`, `config/src/runtime.rs:498-511` | `lease_count_exact`, `lease_generation_stable`, `drain_no_use_after_cleanup`, `Exec.retired_eventually_cleaned` |
| `Drained` | `core/src/managed.rs:45-66` | `no_lost_wakeup`, `done_only_at_zero`, `rank_decreases` |
| `Runtime` | `config/src/runtime.rs:153-252` | `publish_only_current`, `quiescent_current`, `settle_sound`, `task_run_bounded` |
| `Hub` | `config/src/hub.rs:270-417` | `current_always_valid`, `rejected_candidate_is_noop`, `quiescent_matches_source`, `settle_is_causal` |
| `Writers` | `config/src/schema.rs:1426-1774, 2429-2446` | `locked_edit_applies_to_latest`, `refused_edit_is_noop` |
| `Providers` | `cli/src/configuration/providers/live.rs:123-168` | `quiescent_converged`; refuted: `superseded_build_is_published` |
| `Tools` | `core/src/tool.rs:2343-2820`, `core/src/agent.rs:1824-1840` | `name_has_one_owner`, `closed_source_stays_closed`, `no_stranded_tool`, `calls_resolve_against_advertised` |
| `Mcp` | `mcp/src/lib.rs:690-1534`, `mcp/src/shared.rs`, `mcp/src/stdio.rs:457-558` | `connection_owned_or_closing`, `published_is_current`, `removal_fences`; refuted: `Mounts.collision_leaves_revoked_tools_published`, `Call.send_after_revoke_reachable` |

The `#print axioms` lines below make the build show what each headline theorem
rests on. None uses `sorryAx`; `Classical.choice` and `propext` enter only
through `by_cases` on undecidable propositions and `omega`/`simp`.
-/

namespace Bruh.Config

#print axioms Managed.lease_count_exact
#print axioms Managed.lease_generation_stable
#print axioms Managed.drain_no_use_after_cleanup
#print axioms Managed.revoke_use_after_cleanup_reachable
#print axioms Managed.Exec.retired_eventually_cleaned
#print axioms Managed.Exec.closed_all_eventually_cleaned
#print axioms Drained.no_lost_wakeup
#print axioms Drained.done_only_at_zero
#print axioms Drained.rank_decreases
#print axioms Runtime.publish_only_current
#print axioms Runtime.failure_keeps_generation
#print axioms Runtime.quiescent_current
#print axioms Runtime.settle_sound
#print axioms Runtime.task_run_bounded
#print axioms Runtime.quiescent_or_enabled
#print axioms Hub.current_always_valid
#print axioms Hub.revision_tracks_value
#print axioms Hub.rejected_candidate_is_noop
#print axioms Hub.quiescent_matches_source
#print axioms Hub.settle_is_causal
#print axioms Hub.driver_rank_decreases
#print axioms Writers.locked_edit_applies_to_latest
#print axioms Writers.refused_edit_is_noop
#print axioms Writers.external_edit_can_be_lost
#print axioms Providers.quiescent_converged
#print axioms Providers.superseded_build_is_published
#print axioms Tools.name_has_one_owner
#print axioms Tools.closed_source_stays_closed
#print axioms Tools.no_stranded_tool
#print axioms Tools.advertised_iff_direct_callable
#print axioms Tools.calls_resolve_against_advertised
#print axioms Mcp.connection_owned_or_closing
#print axioms Mcp.at_most_one_live_connection
#print axioms Mcp.published_is_current
#print axioms Mcp.revoked_connection_never_published
#print axioms Mcp.publish_requires_unfenced
#print axioms Mcp.removal_fences
#print axioms Mcp.one_setup_per_generation
#print axioms Mcp.stopped_all_connections_closing
#print axioms Mcp.Mounts.collision_leaves_revoked_tools_published
#print axioms Mcp.Mounts.without_collision_mounts_agree
#print axioms Mcp.Call.sends_after_revoke_bounded
#print axioms Mcp.Call.send_after_revoke_reachable

end Bruh.Config
