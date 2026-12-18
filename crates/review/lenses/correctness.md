---
lens: correctness
---
Does the changed code do the right thing on every path it can take? Read it as an
adversary: find the input, ordering or failure that breaks it. A finding names that input
or interleaving concretely.

### correctness/logic — Conditions, boundaries and cases
Severity: high
Check: inverted or wrong conditions; off-by-one at ranges, slices, loops and limits; the
empty, nil, zero, negative, maximum and duplicate cases; integer overflow and truncation;
switch and match arms that miss a case or fall through; early returns that skip required
work; state left half-updated when a function returns early.
Verify: trace one concrete input through the changed code and state the wrong result.
Not a finding: a case the function's contract excludes and every caller respects; a style
preference for another equivalent condition.

### correctness/errors — Errors handled, propagated and classified
Severity: high
Check: errors ignored, swallowed or replaced by a default value; the wrong error returned
or its cause dropped (lost wrapping); an error type or code callers match on changed;
retry or fallback paths that treat a permanent error as transient or the reverse; panics
or aborts where callers expect an error; cleanup skipped on the error path; partial
failure that leaves shared state or persisted data inconsistent.
Verify: name the call that fails and show what the caller then observes.
Not a finding: an error deliberately ignored with a stated reason, when ignoring it cannot
change the outcome.

### correctness/concurrency — Races, ordering and cancellation
Severity: high
Check: shared fields read or written without the synchronization the rest of the code
uses; check-then-act races; lock ordering against other code paths; a lock held across a
callback, I/O or a blocking wait; goroutines, threads or tasks that can leak or outlive
their owner; lost wakeups; channels closed twice or written after close; cancellation or
timeouts acted on too early (before the event they represent) or too late (work continues
after the caller gave up); ordering assumptions between concurrent operations.
Verify: give the interleaving step by step, naming the two paths and the shared state.
Not a finding: state confined to one goroutine or thread by construction; a theoretical
race on a value whose every value is acceptable. An interleaving that needs an unlikely
coincidence, loses no data and only degrades what is shown is low at most, and only when a
small fix exists.

### correctness/lifetime — Resources and ownership
Severity: medium
Check: files, connections, transactions, timers, locks and memory released on every path,
including errors and early returns; use after close, release or reset; a reference kept
past the object's lifetime (caches, closures, callbacks retaining large state); double
release; ownership handed to two owners.
Verify: name the path that leaks or reuses, and what holds the reference.
Not a finding: process-lifetime singletons; resources released by a documented owner.

### correctness/callers — Changed contracts and their callers
Severity: high
Check: when a function, type, error, default, ordering guarantee or side effect changes,
find every caller and implementer, including code outside the diff, and check each still
holds its assumptions. Deleted or renamed behaviour that something still relies on.
Changed defaults that silently change callers' behaviour.
Verify: grep for the callers in the reviewed version and quote the one that breaks.
Not a finding: a caller already updated in the same change, or one that provably cannot
observe the difference.

### correctness/compat — Persisted data, wire formats and public API
Severity: blocker
Check: bytes written to disk, a database or the network change format or meaning; old data
can no longer be read, or new data cannot be read by older peers that must still read it;
protocol messages, field numbers, error codes or status values change; public API or
configuration changes without the migration, version gate or note the project requires.
Verify: show the old and new encoding or signature, and the reader that breaks.
Not a finding: a change to an internal format nothing persists or exchanges; an
intentional, documented break the project allows.

### correctness/security — Untrusted input and secrets
Severity: blocker
Check: injection (shell, SQL, path, template, header); untrusted input reaching
file paths, commands, deserializers or resource limits; missing authorization or
authentication checks; secrets, tokens or credentials in code, logs, errors or test
fixtures; unsafe defaults (world-readable files, disabled verification); denial of
service through unbounded input.
Verify: show the input's path from where an attacker controls it to the sink.
Not a finding: input that only the local, trusted operator controls, when the project
treats it as trusted.
