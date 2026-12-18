---
lens: maintainability
---
Is the change complete and honest, and does it leave the code simpler to change next
time? Look for what the change forgot to finish or clean up.

### maintainability/dead-code — Code the change made unused or redundant
Severity: medium
Check: functions, fields, parameters, flags, branches, hooks or helpers that nothing calls
any more, or that now duplicate a check their callers already make; test-only hooks for
deleted behaviour; config or constants left behind.
Verify: grep the reviewed version for remaining uses and show there are none, or that each
caller already performs the same check.
Not a finding: public API kept for compatibility on purpose.

### maintainability/incomplete — A conversion done at some sites only
Severity: medium
Check: a rename, new helper, new pattern or behaviour change applied to some call sites and
not others; a fix made in one copy of duplicated logic but not its siblings; docs, tests or
fixtures updated in one place but not another that describes the same thing.
Verify: list the sites still using the old form.
Not a finding: sites deliberately left, with a reason in the change.

### maintainability/duplication — A second mechanism for something that exists
Severity: low
Check: new helpers, types or code paths that duplicate existing ones in the codebase;
copy-pasted blocks that should share code; two sources of truth for one fact.
Verify: point to the existing mechanism.
Not a finding: small, intentional duplication that keeps two independent components
independent.

### maintainability/comments — Comments and docs that are false or noisy
Severity: medium
Check: comments, docstrings, error messages and docs that the change made false; comments
naming functions or behaviour that no longer exist; `file:line` citations into code that
moved or was deleted; comments that narrate history, reviews or the author's process
instead of explaining why the code is as it is; TODOs without an owner or tracking item.
A false comment on a contract (what a function returns, when it fails, who owns what) is
medium; a stale aside is low.
Sweep: most statements a change makes false are outside the diff. List every name,
behaviour, guarantee and number the change removes or alters. For each, `git grep -n` the
reviewed version for its identifiers and for the words that describe it (if timeout
semantics change: "deadline", "timeout", "expire"), and for citations of the changed files
(`<file>.go:`). Read every hit in comments, tests, READMEs, package docs and design docs,
and check it still holds. Comments inside the changed hunks count too: a comment the
change edited can still be wrong about the code next to it.
Verify: quote the comment and the code that contradicts it.
Not a finding: wording preferences on accurate comments; an imprecise comment that misleads
no caller.

### maintainability/scope — Changes unrelated to the intent
Severity: low
Check: reformatting, renames, refactors or behaviour changes that the stated intent does
not cover and that make the change harder to review or revert; generated files edited by
hand.
Verify: name the hunk and why it is unrelated.
Not a finding: small adjacent cleanups the change needs, or ones the description mentions.

### maintainability/naming — Names that no longer describe the thing
Severity: low
Check: functions, variables and types whose name now says something different from what
they do after the change (a check that no longer checks, a getter that mutates).
Verify: state what the name promises and what the code does.
Not a finding: naming taste.

### maintainability/complexity — Structure heavier than the problem
Severity: low
Check: abstractions, interfaces, options or generic parameters with a single user;
indirection that hides a simple operation; flags that switch between unrelated behaviours
where two functions would be clearer. A new architectural concept (a layer, state machine,
protocol, persisted marker or format, cross-cutting mechanism) whose benefit is marginal or
whose problem is rare, or that the stated intent does not justify, is medium: it costs every
later change.
Verify: show the simpler form, or what the concept costs against the gain it buys.
Not a finding: structure required by an existing pattern the codebase uses consistently.
