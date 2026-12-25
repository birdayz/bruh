# Reproductions for the durable-execution audit

Throwaway tests. They are not part of the repository's test suite and are not
meant to be merged: each shows a finding of `../REPORT.md` against the code at
`origin/main` `05f323f7`, or checks an assumption of the Lean model.

Run them in a scratch copy of the repository, never in a checkout you keep:

```sh
mkdir /tmp/repro && git -C ~/projects/bruh archive origin/main | tar -x -C /tmp/repro
cd /tmp/repro && export CARGO_TARGET_DIR=/tmp/repro-target

# Journal prefixes (assumptions of Bruh.Durable.Journal) and F3(a)
mkdir -p crates/session-store/tests
cp <here>/session_store_tests_audit.rs crates/session-store/tests/audit.rs
cargo test --locked -p bruh-session-store --test audit -- --nocapture

# F2 (crash loop), its bounded control, and F3(c)
cat <here>/core_agent_tests_durable_append.rs >> crates/core/src/agent/tests/durable.rs
cargo test --locked -p bruh-core --lib audit_ -- --nocapture

# F1 (a call of an attached agent runs again on the controller)
cp <here>/computers_src_tests_audit.rs crates/computers/src/tests/audit.rs
sed -i 's/^    mod commits;$/    mod audit;\n    mod commits;/' crates/computers/src/lib.rs
cargo test --locked -p bruh-computers --lib audit_ -- --nocapture
```

| Test | Shows |
|---|---|
| `audit_every_prefix_of_a_journal_replays_whole_batches` | every byte prefix of a real journal replays exactly the batches whose line is complete; reopening leaves exactly those lines, is idempotent, and the journal continues |
| `audit_forgetting_a_settled_journal_races_with_a_turn_that_starts` | F3(a): a journal with a running turn that is not in the working index |
| `audit_a_crash_loop_in_a_rerun_call_is_never_bounded` | F2: ten restarts, each "attempt 1 of 3" |
| `audit_a_crash_loop_in_the_provider_request_is_bounded` | the bound where it holds: attempts 1, 2, 3, then failed |
| `audit_a_reply_still_owed_leaves_the_working_index_with_its_turn` | F3(c): `needs_work()` is true, the index was told `false` |
| `audit_a_call_cut_off_on_an_attached_computer_runs_again_on_the_controller` | F1 |

All six passed when the report was written; a test here *passing* means the
finding is present.
