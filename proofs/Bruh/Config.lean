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
`Models crates/...:LINE` (line numbers at the commit in `proofs/cited-at`).

| Module | Code | Headline theorems |
|---|---|---|
| `Managed` | `core/src/managed.rs`, `config/src/runtime.rs:498-511` | `lease_count_exact`, `lease_generation_stable`, `drain_no_use_after_cleanup`, `Exec.retired_eventually_cleaned` |
| `Drained` | `core/src/managed.rs:45-66` | `no_lost_wakeup`, `done_only_at_zero`, `rank_decreases` |
| `Runtime` | `config/src/runtime.rs:153-252` | `publish_only_current`, `quiescent_current`, `settle_sound`, `task_run_bounded` |
| `Hub` | `config/src/hub.rs:270-417` | `current_always_valid`, `rejected_candidate_is_noop`, `quiescent_matches_source`, `settle_is_causal` |
| `Writers` | `config/src/schema.rs:1448-1796, 2451-2468` | `locked_edit_applies_to_latest`, `refused_edit_is_noop` |
| `Providers` | `cli/src/configuration/providers/live.rs:123-168` | `quiescent_converged`; refuted: `superseded_build_is_published` |
| `Tools` | `core/src/tool.rs:2414-2913`, `core/src/agent.rs:1932-1948` | `name_has_one_owner`, `closed_source_stays_closed`, `no_stranded_tool`, `calls_resolve_against_advertised` |
| `Mcp` | `mcp/src/lib.rs:692-1536`, `mcp/src/shared.rs`, `mcp/src/stdio.rs:457-558` | `connection_owned_or_closing`, `published_is_current`, `removal_fences`, `Mounts.held_catalog_is_current`, `Mounts.mounts_do_not_steer_the_server`; refuted: `Call.send_after_revoke_reachable` |

`Bruh.Check` fails the build when a declaration here rests on an axiom other
than `propext`, `Classical.choice` and `Quot.sound`, so none uses `sorryAx`.
`Classical.choice` and `propext` enter only through `by_cases` on undecidable
propositions and `omega`/`simp`.
-/
