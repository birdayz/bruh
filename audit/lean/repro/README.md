# Reproductions (throwaway tests, not part of the repo)

Both were run against origin/main 05f323f7 in a scratch clone, never in a checkout of the repo.

```sh
git clone --local ~/projects/bruh /tmp/repro && cd /tmp/repro && git checkout 05f323f7
cp <this dir>/agents_tests_repro_audit.rs crates/agents/src/tests/repro_audit.rs
sed -i 's/^mod panel;$/mod panel;\nmod repro_audit;/' crates/agents/src/tests.rs
cat <this dir>/core_messaging_tests_append.rs >> crates/core/src/messaging/tests.rs
cargo test --locked -p bruh-agents -p bruh-core --lib --no-fail-fast repro_ -- --nocapture --test-threads 1
```

Each test asserts what the specs say and fails on the code as it is; `run-agents.txt` has the output.

| test | finding | what it shows |
|---|---|---|
| `repro_finding1_a_reply_to_the_root_is_lost_across_a_restart` (agents) | 1 | The root has a journal and a durable inbox. A human message typed while it is busy is stored in `root.jsonl.inbox/`; the child's reply queued beside it is not. The child's journal records `Replied`. After a suspend and a reopen from the same journals the human message is back and the reply is gone, with nothing owed. |
| `repro_finding2_silent_step_after_a_joined_note_erases_the_answer` (agents) | 2 | `helper` consumes request #1 and answers "The answer is 42."; a sibling's note arrives during that provider request and joins the turn; the model says nothing to it. The root receives `[reply from helper to #1]\n(no reply)`; `last_reply` stays empty. |
| `repro_finding2_silent_step_after_a_joined_note_erases_a_session_requests_answer` (core) | 2 | Same through the cross-session ledger: the request's outcome is `Completed` with text `(no reply)` although the turn's final message was "the final answer". |
