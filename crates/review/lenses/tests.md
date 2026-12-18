---
lens: tests
---
Do the tests prove what the change claims, and would they catch it breaking again? A test
that passes whether or not the change is there proves nothing. Judge tests by what they
would detect, not by how many there are.

Procedure, before applying the rules: list every test the change adds or modifies, and
every behaviour the change adds or fixes. For each test, write down (1) the behaviour it
claims to pin, (2) what it does if the fix is reverted or the behaviour breaks: fails,
passes anyway, or hangs, and (3) every way it can pass without proving anything (an
assertion only on "some error", a branch skipped when an error has another type, a timing
window, an early return, a retried closure). For each behaviour, name the test that
reaches it, or none. Every gap you find is a finding.

### tests/claim — Each behaviour change is exercised
Severity: high
Check: every behaviour the change adds or fixes has a test that drives it through the real
path a user or caller takes, not only a helper in isolation. A bug fix has a regression test
reproducing the exact shape that failed. Error paths and boundaries the change touches are
covered, not only the happy path.
Verify: name the behaviour and show that no test reaches it, or that the only test calls
something else (a mock, a different function, a path the fix does not touch).
A missing test for the change's main claim is high; for a secondary edge path, low.
Not a finding: pure refactors with existing coverage of the behaviour; documentation,
comments and build metadata; declarative configuration read only by a tool outside the
repository (review lenses, editor or agent settings), where a test could only restate the
configuration.

### tests/vacuity — Tests would fail without the change
Severity: high
Check: assertions that hold for the old code too; tests whose setup never reaches the
changed branch; expected values computed by the code under test; assertions only on
"no error" or "not nil" where the value matters; fault-injection tests that inject the
code's own constant instead of the literal the real system sends; tests that only run
under conditions CI never meets.
Verify: describe how the test would behave with the change reverted, from reading it.
Not a finding: a test whose mutation check is already recorded in the change (for
example, a commit or note showing it failed before the fix); a test that some other,
hypothetical wrong implementation would also pass: only reverting the change counts.

### tests/determinism — Flaky by construction
Severity: medium
Check: sleeps used as synchronization; assertions on wall-clock timing; races between a
timer and real I/O; dependence on map, set or goroutine ordering; shared state, ports,
files or database keys between tests that run in parallel; reliance on network or
external services the tests do not control; unbounded loops waiting for an event that
may never come.
Verify: name the ordering or delay under which it fails or hangs.
Not a finding: a bounded wait for an event that is guaranteed to arrive, with a timeout
generous enough for a loaded machine.

### tests/weakened — Assertions removed or loosened
Severity: high
Check: assertions deleted, made less specific, or rewritten to match new output without
an explanation of why the new output is right; tests skipped, disabled, marked flaky or
turned into TODOs; tolerances widened; expected errors broadened.
Verify: quote the old and new assertion and say what the old one would have caught.
Not a finding: an assertion changed together with an intended, explained behaviour change.

### tests/isolation — Tests interfere with each other
Severity: low
Check: tests that share mutable globals, fixtures, keys or files without isolation; test
order dependence; cleanup missing so one test's leftovers change another's result.
Verify: name the two tests and the shared state.
Not a finding: shared read-only fixtures.
