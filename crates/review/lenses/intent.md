---
lens: intent
---
Does the change do what it says, everything it says, and follow the project's own rules?

Procedure, before applying the rules:
1. List every claim in the description and commit messages, one per line.
2. Read the repository's instruction files (`AGENTS.md`, `CLAUDE.md`, and every file they
   point to for code, comments, tests, validation and documentation) in the reviewed
   version. List each rule that could apply to this kind of change, quoting it.
3. List every mechanism the change adds (a type, state, protocol, marker, pass, cache,
   pairing or recovery scheme), with roughly how many lines it takes, and the claim of the
   intent that needs it. A mechanism no claim needs, or one that only serves a rare edge
   case of a claim, goes to intent/proportion.
4. Go through the diff hunk by hunk and check each hunk against every listed rule, and
   each claim against the diff. Rules about comment length and style, test placement,
   validation lanes, compatibility records and trackers count; they are easy to skip and
   reviewers in this project enforce them.

### intent/claim — The change does what it claims
Severity: high
Check: every claim in the PR description or commit messages (behaviour fixed, cases
covered, tests added, measurements, "no behaviour change") is backed by the diff or by
evidence the change includes; nothing the description promises is missing; the change
does not do something significant the description hides.
Verify: quote the claim and show the code or test that contradicts or fails to support it.
Not a finding: claims about follow-up work the description marks as not done.

### intent/proportion — Machinery out of proportion to the intent
Severity: medium
Check: weigh the change as a whole against what it is for. A new concept (a layer, state
machine, protocol, persisted marker or format, cross-cutting mechanism), or a large share of
the diff, that serves edge cases the intent does not need, or whose cost to every later
change outweighs its gain, is one finding here, naming the machinery and the smaller change
that would meet the intent (often: document the edge case as a limitation). Report it once
for the whole change; do not also report each edge case inside that machinery.
Verify: name the machinery, its size, and what the intent needs instead.
Not a finding: machinery the intent itself calls for, or that an existing pattern requires.

### intent/project-rules — The repository's own rules
Severity: medium
Check: read the repository's instruction files (`AGENTS.md`, `CLAUDE.md`, and the files
they point to, such as contribution or validation guides) and check the change against
the rules there: required tests and validation, forbidden patterns, error-handling and
comment conventions, documentation that must be updated, compatibility records that must
be kept. Cite the rule.
Verify: quote the rule and the hunk that breaks it.
Not a finding: a rule the instruction files mark as not applying to this kind of change;
personal style not written down anywhere.

### intent/docs — Records kept in step with behaviour
Severity: medium
Check: user-visible behaviour, configuration, compatibility or limits changed without
updating the places the repository records them (README, docs, changelog, compatibility
or divergence lists, TODO or status trackers the project keeps current); a tracker marked
done for work the change does not finish.
Verify: name the record and what it now says wrongly.
Not a finding: internal changes with no documented surface.
