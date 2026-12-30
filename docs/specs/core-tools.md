# Core tools

The built-in tools are `read`, `write`, `edit`, and `bash`, plus `tasks` once an
agent has a task table. Frontends may also install tools backed by an outside
interface, such as `browser` and `desktop`. Everything the
model can do to the machine goes through a `Tool`; provider-backed tools do not
become part of the provider seam.

`sleep` is not offered to real sessions. It is the test fixture for slow,
parallel and background calls (`Parallel`, `Async::Sometimes`, no resources
held), registered only beside a mock script (`BRUH_MOCK_SCRIPT`), through
`bruh_core::mock::register_tools`.

## Effect class

Each tool declares an `Effect` ([RFC 0035](../rfcs/0035-durable-execution.md)):
what running a call again after an exit would do. Recovery reruns a call that
may have started only for `ReadOnly` and `Idempotent` tools (and `Detached`
ones whose spool exists, which reattach; without one they are lost); an
`Effectful` call cut off while running is reported lost, never repeated. The
class is the tool's on the agent's current target: a machine tool of an agent
attached to a computer, connected or not, is `Effectful`. The default is
`Effectful`; a tool is relaxed only on purpose. The class is per tool, not per
call, so a tool with any repeating action stays `Effectful`. What recovery
guarantees with these classes is proved in Lean:
[lifecycle](lifecycle.md#what-recovery-guarantees).

| Tool | Class | Why |
| --- | --- | --- |
| `read`, `sleep` | ReadOnly | Observe or wait. |
| `speech` | ReadOnly | Its only action is `status`. |
| `write` | Idempotent | The whole content is in the call. |
| `skills` | Idempotent | `list` observes; `load`'s session record is written with its result, so a call that was not journaled left nothing to repeat. |
| `edit` | Effectful | A search/replace may apply twice. |
| `tasks` | Effectful | `collect` consumes a result, `cancel` stops work. |
| `bash` | Detached | A local command runs under a supervisor that outlives bruh, so running its call again reattaches ([bash](#bash)). |
| `script`, `agents`, `browser`, `desktop`, `phone`, `compute`, `review`, `widgets`, `secrets`, elicitation | Effectful | Run code, send, spawn, drive something or mint new state. |
| MCP tools | from annotations | [MCP](mcp.md#calls-and-names). |

A wrapper (plugin binding, secret substitution, MCP output cap, no-sudo
projection) forwards the class of the tool it wraps, so wrapping never changes
what recovery does. Computer routing forwards it only while its agent is on
`local`: a tool routed to another computer is `Effectful`, since nothing there
can be reattached, and its call is recovered as such.

For first-class local/SSH execution targets and target selection, see
[Computers](computers.md). File-tool matching and formatting remain shared.

## Images

**implemented.** Every image a tool returns — `read`, `browser`, `desktop`,
an MCP server — goes through `bruh_core::images` twice. No
tool has to remember this, and none can forget it.

**Admitted, once, as the result enters history.** Every image is decoded,
because sending one a provider cannot read is worse than not sending it: the
provider refuses the request, history resends the image, and every request after
is refused too. Seen live, two providers answer a corrupt PNG with a 400, one of
them calling it "over 8000 pixels". A valid header is not enough; a truncated
body has one. So an image that does not decode, or is not a PNG, JPEG, GIF or
WebP by its own magic bytes (an SVG from an MCP server, say), is not admitted,
and the result's text says why. A PNG or JPEG is kept exactly as the tool
returned it, under the type its bytes declare rather than the one the tool
claimed. GIF and WebP become PNG, losslessly and at their own size, because PNG
and JPEG are what every provider takes. Nothing over 20 MB is decoded. Nothing
is resized: history keeps what the tool drew.

**Fitted, for each request, to the provider receiving it.** A provider declares
the longest side and the most bytes worth sending one image at
(`RequestLimits::image_edge`, `image_bytes`; [provider](provider.md)). Every
image in history is resent every step, so its size is paid on every request, and
what is worth sending depends on the provider: one scales any longer edge down
anyway and caps a request at 32 MiB, another takes hundreds of megabytes. An image over either is sent as a copy scaled to fit the edge and
re-encoded: lossless PNG when it was a PNG, was scaled, and still fits; JPEG at
falling quality otherwise, transparency flattened onto white; smaller again if
even that does not fit. The copy never costs more than the original — a heavily
compressed JPEG re-encoded at a higher quality gains bytes while losing pixels
(seen in the lab: 288 KB at 3200 pixels became 368 KB at 2000). Switching
provider fits again from the original. Each copy is made once per image and
limit and reused, so every step sends identical bytes and the prompt cache
holds; compaction measures the request as fitted, not history.

Run over the 83 images of the session that first hit a 32 MiB request cap,
fitting to 2000 pixels and 500 KB took 42.4 MB to 29.1 MB; none grew, none
exceeded 500 KB, the slowest took 684 ms.

The request says what changed, after the tool's own words, so the model knows
what it is looking at: `[image: 3200x1080 image/jpeg of 1711821 bytes, sent to
this model as 2576x869 image/jpeg of 403773 bytes to fit its 2576 pixels and 500
KB; the original has more detail]`, or "re-encoded as" when no pixel moved. With
several images each note names which (`image 2 of 3`). History keeps the tool's
words alone; admission notes ("converted to", "not sent" and why) are part of
the result, since they are true for every provider.

**A coordinate space is never rescaled.** No provider may declare an
`image_edge` below `IMAGE_EDGE_FLOOR` (2000), and a tool whose screenshot is
clicked on keeps it within that, so fitting can only re-encode it and every
pixel stays where the tool's mapping says it is. `desktop` captures at most 1280
on the longest edge; `browser` bounds its viewport to the floor.

## Presentation

A tool may implement the frontend-neutral `ToolRenderer` seam and return a
structured presentation alongside its ordinary text result. The text remains the
authoritative answer sent to the model. Presentation is derived from the durable
request and response both when the tool finishes and when a session resumes, so
it adds no second copy of large edit or write bodies to JSONL. A presentation
its call and result cannot rebuild (a script's execution, a command's commits or
the tests it ran, a skill a call loaded, a message a script sent) is the exception: it is journaled in the
call's execution record and restored from there, by core on resume and by a
frontend replaying a journal (a child's, or one whose history compaction
shortened), which takes the record written right after a result as that
result's, and bounds it as core does. Known limitations (docs/TODO.md): core
restores a presentation by call ID, so a call ID reused within a conversation,
or a background script's final audit after its receipt, can put a card on
another result of that ID; frontends also key exchanges by call ID. There are four
kinds (`ToolPresentation`): a *diff* (`edit`, `write`), whose lines carry semantic
kinds (context, added, removed, hunk, summary); a *command* (`bash`; see [Shell
commands](#shell-commands)); a *code execution* (`script`; see
[scripting](scripting.md)); and *skills* (the `skills` tool's loads; see
[plugins § Skills reference plugin](plugins.md#skills-reference-plugin)). None
carries terminal colours or escape codes. A call whose result proposes plugin facts ends
(`ToolEnd`) only once they are committed, as what was committed: a refused load
ends as the refusal and is never shown as loaded.
Frontends choose how they look and fall back to the literal, bounded tool output
when no presentation exists.

A script's presentation also carries what its nested calls sent to other agents
and sessions (`messages`, [agents § Messages a script sent](agents.md#messages-a-script-sent)):
at most 16 in the audit's order, the rest counted, each body and answer at most
8 KiB with its full size kept.

A script's presentation also carries its activity: what its nested calls
amounted to, one group per kind, counting every call ([scripting §
Presentation](scripting.md#presentation)). Each group lists at most 64 explore
actions, 32 commands and 32 pages, each string at most 1 KiB, the rest counted;
a script presentation restored without activity gets one derived from its
itemized calls. Every call, itemized or not, is also recorded in the session's
call log beside the journal ([scripting § The call log](scripting.md#the-call-log)),
which no presentation carries and nothing replays.

A presentation is bounded however much its tool wrote: a diff line is clipped at
1 KiB with `…`, and one presentation carries at most 256 KiB of diff text over
all its files; the lines past that become a `… N more lines` summary, and the
added/removed counts stay whole. Commits have their own 128 KiB bound (§
Commits). Core applies this wherever a presentation is
made or restored, so a journal written before the bound opens within it too. A
transcript page has to carry at least one whole result; an unbounded one could
outgrow what a client accepts and leave it unable to load the conversation.

The renderer sees failed results too, and decides for itself whether it has
anything to add: a diff of an edit that did not happen would be a lie, while a
search that found nothing is still a search. A renderer behind a computer route sees the exact body its tool wrote. Resolved
target provenance is metadata, never a prefix inserted into canonical content.

Calls and results are rendered as one exchange. Live and resumed transcripts use
the same exchange projection, so a bespoke renderer cannot make replay look
different from the operation that originally ran.

A running TUI call counts up its age right after its spinner once it passes a
second (`⠋ 12.4s bash cargo test`). When it finishes, the glyph replaces the
spinner and its measured duration takes the timer's place, in the same format,
so nothing on the row moves: `❯ 30.0s bash cargo test`,
`• 1m30s read {"path":"big.log"}`, `✘ 340ms bash false`. Durations below one
second use milliseconds, below a minute tenths of a second, then minutes with
two-digit seconds; a remote computer's badge follows the duration. Background
task completions (`⇣ task 3 bash finished · 1m30s`) use the same format. Core measures each call independently, including failed
calls, and carries optional elapsed time on its result and completion event.
The session preserves it for replay; old or synthetic results without a measured
time omit the duration rather than inventing one.

Deferred calls report the kickoff's duration first. Background completion reports
the task's full elapsed time, from acceptance (including queue time) until it
finishes or is cancelled, never until somebody eventually collects it. This
frozen duration survives collection and appears in `tasks list`. `tasks collect`
returns it as elapsed metadata, preserving the original output, encoding, result
metadata, error status, images and rich presentation. Legacy ordinary text results
also retain the `Task duration: 1m30s` footer; raw text and declared JSON bodies
are never changed by collection. Its heading uses the collected task's duration, not the time spent
looking up an already finished result.

`edit` presents every changed line as a unified-diff-style block, with at most
three unchanged lines on either side and addition/removal totals. Lines are
diffed within each replacement, so unchanged lines inside a large `old`/`new`
pair are context rather than a removal and re-addition; runs of more than six
unchanged lines are split into separate hunks. `write`
presents short files as additions and bounds long files to the first twelve and
last four lines with an explicit omitted count. Tool errors retain the ordinary
literal error rendering.

A presentation names the file it shows (`path`), so a frontend can pick a
syntax highlighter by extension, and each line may carry its line number in the
file: the old file's for a removal, the new file's otherwise. `write` knows its
line numbers from `content`. `edit` reports where each edit's first match starts
in its result text — `(1 replacement at line 42)`, `(2 replacements from 2
edits, at lines 42, 7)` in edit order — which is useful to the model and is the
only durable record of it, since presentation is rebuilt from request and
response. The renderer numbers an edit only when that is unambiguous: no
`replace_all` edit that changes the line count, and a result that carries the
lines. Older results without them render unnumbered. The renderer reads them
from the result's first line only: the excerpt below it (see
[edit's result](#result)) is file text and may contain anything.

The TUI draws these as a code block: a line-number gutter, a sign column, the
text highlighted with tree-sitter for the file's language, and a tinted
background across the whole row for removals and additions. Colours come from
the configured Neovim-style colour scheme (see `config.md`, Syntax colours). Removals are
highlighted as one document and context plus additions as another, so each line
is parsed alongside its neighbours on its own side of the change. An unknown
language keeps the tints and loses only the colours.

### Shell commands

**implemented.** Models explore through `bash`. Over bruh's recorded sessions
(163 sessions, 56,300 bash calls) 44% of calls only print files, list
directories and search them — `sed -n '120,350p' a.go && rg -n 'fn main' src` —
and 70% begin by `cd`-ing into a directory, usually the one the session is
already in. Drawn as command lines, the transcript says how the model typed
rather than what it looked at, and the first forty columns of most headings are
the session's own path. A `read`/`grep`/`glob` tool family would not fix that:
the models we run were already offered `read` and made 990 calls to it against
15,000 shell commands that print files, and the vendors of those models moved
exploration into the shell themselves (Codex dropped its `read_file`,
`list_dir` and `grep_files`; Claude Code's native builds replaced `Glob` and
`Grep` with search programs run through `Bash`). So the shell stays the tool, and its presentation changes.

`bruh-shell` parses the command with tree-sitter-bash and describes it as a
`Shell`: the directory a leading `cd DIR &&` or `cd DIR;` moved into, the rest
of the command as written, and — when that is all it does — what it read
(`Read path lines`), listed (`List path pattern`), searched (`Search pattern
paths glob`) and counted (`Count path`), in order, with paths relative to that
`cd`. The grammar hangs a redirection written after a list's last command on the
whole list (`cd x && make 2>&1 | tail` parses as `(cd x && make) 2>&1 | tail`),
so the tree is flattened and each redirection moved back onto the command it
follows before pipelines are formed.

A command is described as exploration only when every program in every pipeline
stage is known to read without writing — `cat`, `sed -n` with printing scripts,
`head`, `tail` (not `-f`), `nl`, `awk` without `system()` or output redirection,
`rg`, `grep`, `git grep`, `ls`, `find` without `-exec`/`-delete`, `fd` without
`-x`, `tree`, `wc`, filters such as `sort` (not `-o`) and `uniq` (one operand)
— every redirection goes to `/dev/null` or another descriptor, and every command
substitution is itself exploration. An unknown program, an output redirection,
a heredoc, a parse error or a program named by a relative path (`./cat`) and the
command has no actions. The presentation hides the command line, so the rule is
asymmetric on purpose: a missed exploration costs a line of noise, a write drawn
as a read would hide what the agent did. Pipelines narrow what came before: a
filter `grep` after a listing is the listing's pattern, after a single read it
makes the read a search, and `head`/`sed -n` after a single whole-file read is
its range (`nl -ba f | sed -n 30,60p` reads lines 30–60 of `f`). A `for` loop
over literal values describes its body once per value.

The bash renderer presents a command only when it has something to say — a
leading `cd`, actions, commits it made (§ Commits) or tests it ran (§ Test
results) — with the number of lines printed and the exit status
it failed with, read from the notes the tool itself appends. Describing a call
takes about 75 µs, so replaying a long session's retained history is not
noticeably slower.

The TUI draws a single action as the heading (`❯ Read src/a.rs:120-350`,
`❯ Search fn main in src · 14 lines`) and several as `❯ Explored` above one row
per action, with the verb shown once for a run of the same verb. Neighbouring
reads of one file merge their ranges and neighbouring searches for one pattern
merge their places, which is how a `for` loop over directories reads. Line
ranges take the scheme's `@number` colour and patterns its `@string` colour;
paths longer than 72 columns lose their middle directories. Paths are shown
relative to the session: a `cd` into the session's directory disappears, a `cd`
below it prefixes the paths, and one elsewhere is folded into a single action's
path or said once (`· in ~/other`) above several. A read whose range already
says how many lines it printed shows no count. A search or listing that exits 1
having printed nothing found nothing, which is an answer, not a failure: it
reads `· no matches` with the ordinary glyph. Any other failure keeps `✘` and
shows the last lines of the output, where the complaint is. A command that is
not exploration keeps its literal line and output, without a `cd` into the
session's directory, and with `· in DIR` when it ran elsewhere; the running
spinner line drops that `cd` too. That literal command is syntax-coloured as bash
and keeps its line breaks, as [markdown.md](markdown.md) specifies for tool rows.

### Commits

**implemented.** The command says whether to look, and git says what happened.
A command whose shell parse runs `git` with a subcommand that can commit
(`commit`, `cherry-pick`, `revert`, `merge`, `am`, `pull`, `rebase`) or push
(`push`), after any of git's own options (`git -c k=v -C repo cherry-pick …`),
as a command the shell parse finds (anywhere in it: after `&&`, on a later
line, inside `if` or a loop; `/usr/bin/git` too; through `sudo`, `env`,
`timeout`, `nice`, `xargs`, `command`, `exec` or `nohup`), not as another
command's words (`echo git commit`), is watched. Git invoked inside a script file
the command runs (`./release.sh`) is not visible to the parse and is not watched.

Before a watched command runs, `bash` takes a read-only snapshot of the
repository its first committing git (else its first pushing one) runs in (at
most 5 s): its git directory, how many entries
`HEAD`'s reflog has, the branch `HEAD` is on and every remote-tracking ref. No
repository there is an empty one, so a command that creates one shows all it
made. After the command, a second snapshot also reads `HEAD`'s newest 64 reflog
entries (counted from their own tagged lines, with signature checks off, so
`log.showSignature` adds none). The entries the command added name the commits it made, oldest first,
whatever it printed (`-q` included): a commit (`commit`, `--amend`, initial,
a resolved merge), a merge or pull that made a merge commit, a cherry-pick,
revert, `am` and each rebase step that wrote a commit. A fast-forward, checkout,
reset or rebase's start and finish moved `HEAD` to a commit that already existed and is
none. Git writes reflog messages untranslated. Each commit's branch is the
one its summary line named, else the one `HEAD` is on after the command, else
`detached HEAD`. Another process committing in the same worktree while the
command runs is indistinguishable from it.

Git's summary line, `[branch abc1234] subject` (with `(root-commit)` before a
first commit's hash, `detached HEAD` as the branch), still counts for a
committing command: it adds a commit the snapshots did not see (one made in
another repository than the first committing git's, or every one when a
snapshot failed or the call was reattached after a restart and has no before).
The line alone is not proof — `git log` with a custom format or a printed file
can contain one — so the command must also run a committing git.

`bash` then runs one read-only describing script per commit (three `git show`
calls: header, statuses, counts; the hash as a commit, past any file or ref of
that name; a merge's files and counts both against its first parent; no pager,
colour or external diff; git's stderr discarded; at most 4 MiB on every computer,
and 10 s for the second snapshot, every commit and every push of a call together), on the
same computer and from where the command ran, first changing into the directory
the command's own `cd`s had moved it to when that git ran, and then the one its
`git -C` named. A `cd` counts wherever it stands among the commands joined by
`;`, `&&`, `||` and newlines (`set -e; cd wt; …; git commit` too), and
several join (`cd a; cd b` is `a/b`). One in a pipeline, a subshell, `if` or a
loop moves nothing, and one whose operand is not literal (`cd "$dir"`, `cd -`,
a bare `cd`) leaves the directory unknown, so the snapshots run where the
command started. Separate worktrees have separate `HEAD` reflogs, so a snapshot
of the wrong one sees nothing of a quiet commit:
local shells run the snapshots and scripts themselves, remote ones through their transport, with the
same scripts and parsers (`bruh_core::tools::commit`), so each computer's own
shell expands `~`. A commit in another repository than the first committing
git's is looked for in that one's directory and, not found there, keeps its
summary line. Text a login shell prints first is skipped. It yields the full hash, author, email, author date, the whole message
(8 KiB), each file's status (added, modified, deleted, renamed or copied, with
the old path) and line counts (none for a binary), up to 300 files and the rest
counted, and the lines added and removed over all of them; at most 16 commits
per call, more not listed. Output that stops short of the
counts lists no files rather than files that would read as binary. When git
cannot say more (it failed, ran out of time or bytes, or a transport cut its
output off), the summary line's branch, abbreviated hash and subject (or the
reflog entry's hash and subject) stand alone.

A command that runs `git push` reports each remote-tracking ref the push moved
(`Command::pushes`, at most 16): the remote, the branch, where the push started
(none for a new branch), where the ref is, and the commits it brought there,
oldest first: those past where it started, or for a new branch those on no
other branch of that remote; at most 256 listed, older ones counted. Where it
started comes from the ref's own reflog: the value before the oldest of the
newest run of `update by push` entries the command added. A fetch in the same
command (`git pull --rebase && git push`) moved the ref first, so the commits it
fetched are not counted as pushed. A ref whose newest reflog entry is not
`update by push`, or that has no reflog (`core.logAllRefUpdates=false`), moved
some other way and is no push. A push to a URL, or a remote without
remote-tracking refs, moves none and is not seen. The snapshots are of one
repository: where the first committing git's `-C` points, else the first
pushing one's; a push in another repository than the commits' is not seen. A push is a fact about
hashes, not a change to an earlier card: the transcript is append-only, so a
frontend marks every commit card of the conversation whose hash a push listed
as pushed (to that remote and branch), whichever call showed it.

### Merges

**planned; the web card is implemented against demo data.** A command that runs
a merging git (`merge`, or `pull` that merged or fast-forwarded) reports each
merge (`Command::merges`): its outcome (`merged`: a merge commit;
`fast_forward`: the branch moved and nothing was committed; `conflicted`: git
stopped with `MERGE_HEAD` set), what was merged as the command named it, the
branch merged into, both tips before, their merge base, and the merge commit or
new tip. It lists the commits brought in (reachable from the merged tip, not
from the old one) and the commits the target gained since the fork, newest
first, each with hash, subject, author and date; older ones are counted. A
stopped merge lists its unmerged paths, git's conflict kind and the conflict
regions in each. A merge commit lists the paths its parents conflicted in,
recomputed read-only with `git merge-tree --write-tree --name-only`, and how
each was resolved: as ours, as theirs, edited, or deleted. The merge commit
itself is still one of the call's commits; a frontend shows it as its merge.

The commits and pushes ride on the tool result and its presentation
(`Command::commits`, `Command::pushes`), so a command that is not exploration is
still presented when it committed or pushed. On the web protocol they, merges
and test runs travel as typed effects ([web § Protocol](web.md#protocol)).
That presentation cannot be rebuilt from the call and its result, so it is
journaled with them (an execution record with no nested calls) and restored on
resume, as a script's is. A presentation carries at most 128 KiB of commit text:
each commit keeps its header, its body clipped to what is left, then the files
that fit (paths clipped to 1 KiB), the rest counted; totals stay whole. Its
pushes keep their remote and branch (1 KiB each) and, over all of them, the
newest 1024 commit hashes, older ones counted. A
script's nested calls' commits and pushes gather on its `CodeExecution::commits`
and `CodeExecution::pushes`, in call order (a counted call's, past the itemized ones, after them). The web transcript shows each as AI Elements' Commit card under the tool
call (a command's or a script's): author initials, subject, short hash, branch, author, relative date and
total counts, opening to the body and the files with their status and counts.
A card whose commit a push in the conversation listed shows where it went
(`pushed to origin/main`). Each push also appears under its call as one line:
how many commits, the remote and branch, and the range.

### Test results

**implemented.** A shell command that runs a test runner, as the shell parse
reads it (a program named `pytest`, `jest`, `vitest` or `nextest`, or one whose
first arguments say `test`: `cargo test`, `go test`, `npm test`, `npm run
test:unit`, `bazel test`, `uv run pytest`; reading a test file is not), has its
output read line by line as it streams, both streams, colour codes removed (`bruh_core::tools::test_report`):
the whole of it, not only what the result keeps, so a long run keeps its totals.
Nothing is run and nothing is guessed: only lines a runner prints count. Runners:
libtest (`cargo test`: each binary's `test result` line, named by its
`Running` line even when that came on the other stream; `---- name stdout ----`
sections), nextest (`Summary`, `FAIL [` lines and their output), `go test`
(`--- FAIL/PASS/SKIP` and package lines; with `-v` a test's log before its
`--- FAIL`; without `-v` the counts are of packages), pytest (the closing
totals, `FAILED`/`ERROR` short summaries, verbose per-file lines), Jest
(`Tests:`/`Time:`, `PASS`/`FAIL` files, `●` failures), Vitest (`Tests`/
`Duration`, per-file `✓`/`❯` lines, ` FAIL  file > test` failures) and
`bazel test` (one line per target; counts of targets). The report has the
runner, what the counts count, passed, failed (when the counts are of tests,
never fewer than the failures listed), skipped, the run's duration, up to 64 suites with their counts where
the runner gave them, and up to 20 failures with their suite and up to 20
lines / 1500 bytes of what they printed; the rest counted, and how many tests
the runner's filter left out where it said (libtest's `N filtered out`,
summed). A run that ran nothing is reported when the runner printed its own
summary saying so (a filter that matched no test: all counts zero, with what it
left out); a test command whose output has no runner summary and no results
(stopped at a compile error) has no report. Remote shells read the text that
came back.

The report rides on the tool result and its presentation (`Command::tests`), so
a command is presented when it ran tests. Like commits, that presentation
cannot be rebuilt from the call and its result, so it is journaled with them (an
execution record with no nested calls) and restored on resume; a script's nested runs gather on
`CodeExecution::tests` in call order (at most 8). The web transcript shows each
as AI Elements' TestResults under the call: runner, total in the reported unit
and duration when known. A single outcome needs just one count ("1 test
passed"); mixed results show the breakdown and a proportional bar. A zero
total says no tests matched when the runner counted filtered tests, otherwise
that no tests ran. Show filtered counts separately, outside the total. Show
failures with their suite and output; long output and long failure lists
expand in place. The suites start closed. A suite the output did not name
(`cargo test -q` prints no
`Running` lines) is numbered by its runner ("cargo test run 2"); a lone one is
not listed, since it would only repeat the totals.

Status markers: **implemented** — the code does this and there is a test.
**intended** — specified, not yet built.

## Background completion

### Choosing background mode

Optional background execution defaults to foreground. The injected `background`
field advises opting in only when another model step has useful independent work
to do before the result is needed, or when a service must remain running. Duration
alone is not a reason to opt in. Starting one or several finite calls and then
immediately collecting them adds orchestration without freeing useful model work.
Independent foreground calls in the same response already run concurrently;
core still respects each tool's `Concurrency` declaration.

The default system prompt reinforces foreground batching with a concrete example:
run tests and lint as two foreground calls in one response, rather than background
calls followed by collection. When background execution is appropriate, the
system prompt requires `background: true` with the command itself kept in the
foreground, rather than detachment with `&`, `nohup`, `disown`, or `setsid`, unless
the user explicitly requests shell detachment. This applies to dev servers and
jobs the user asks to start without waiting. The runtime tracks the job through
its `future_id`; it runs until it ends, is cancelled, or loses its owner. A
one-shot run waits for unfinished finite root tasks and delivers their completion
notices as further turns ([lifecycle](lifecycle.md)). If a wait limit is
configured, it stops what is left at the limit.

Use `bash.service(command)` (local Bash with `background: true, service: true`)
for a session-owned process such as a dev server. It remains inspectable and
cancellable like other background work, but does not keep a one-shot run
waiting. Orderly shutdown stops it. Run the server in the foreground of its
shell; this is not shell detachment. For a service the user wants to outlive
its owner, use local Bash's explicit `detach: true` instead. Where Bash offers
`detach`, the `background` field description points to local detachment only
for services that must outlive the session.
This is guidance, not enforcement: no runtime heuristic overrides `background: true`.

[Agent scheduling](scheduling.md) separates operation ownership from foreground
observation. `background: false` waits for the completed result or a documented
foreground handoff (as with `bash` and `script`). Only eligible human
input can hand off an interactive coordinator. Agent or runtime input, task
completions and control wakeups do not change its result into a receipt. Queued
input enters the next provider request after every call in the current response
has one committed result. This is not a requirement to background
every slow call; execution deadlines, explicit interruption/cancellation and
declared concurrency/batch ordering still apply.

### Completion delivery

**implemented.** An explicit background invocation is answered immediately after
admission with a `future_id`. This is an opaque owner-qualified string
(`<uuid>:<local-id>`), not a numeric table index. Every new task table receives a fresh UUID scope;
clones of the same live table retain that scope. Receipts, task list entries and
model completion notices name that same scoped handle. `tasks status`,
`tasks tail`, `tasks collect` and `tasks cancel` accept it as a string and
verify the scope before looking up work. These operations only accept visible
tasks; guessing a foreground ID never grants access. `tasks status` inspects a task's state, readiness,
collection state and elapsed time without consuming its result. For nested
callers (`script`), `list` and `cancel` also carry structured JSON values via
`Done::with_value` while keeping compact text for direct model responses.
`status` and pending `collect` return JSON in both modes.

For a running local Bash command, `status` and structured `list` entries include
`pid` and `pgid` while bruh waits for the shell. The shell leads its process
group, so these numbers match; its workers can have different PIDs. A script's
entry reports the pair when it has exactly one such live awaited command.
Explicit background jobs report their own IDs, not the script's. Omit unknown
IDs, including for remote and elevated commands, withheld live output and
queued or completed work. These are snapshots, not handles: use `cancel` to
stop work, since the OS can reuse IDs.

`tasks tail` takes a task ID and an optional `lines` count (default 40, range
1–200). It returns the most recent retained live output from a visible task,
without waiting for it, taking its result or changing completion delivery. It is
plain text in both modes, including an empty string in scripts when nothing has
been published yet. It preserves write order across stdout and stderr, and
marks a retention gap if the selected text reaches one. It reads the same
bounded UTF-8 output as the live view; output withheld from the live view is
not available through `tail`. A foreign, invisible, or expired task output is
not accessible.

A handle copied into another task table or an independently owned fork fails
explicitly, never collecting or cancelling a coincident local task. A restart
keeps the handles of the same session: a new runtime has a new owner scope for
new work, but the tasks its journal recorded are re-registered under the
`future_id`s they were issued with
([lifecycle](lifecycle.md#background-tasks-across-a-restart)), so status,
collect and cancel with an old handle keep working, and an old handle the
journal recorded but did not keep (collected or cancelled before the restart)
fails saying it predates a restart. A handle no journal of this session issued
fails saying it belongs to another session, a fork or an earlier runtime that
did not record its tasks.
Replacing history on the same live agent does not replace its operation owner. Legacy bare numbers,
whether JSON numbers or numeric strings, fail explicitly because their owner
cannot be established; they do not alias current operations. This applies to
direct calls and the script bridge alike. Internal task counters and display
events may still use local numeric IDs under their owning table.

A kickoff receipt or a foreground handoff is not a result. It names the original
operation, which keeps running. A service receipt advises checking readiness
with status and tail, not collecting the service before answering, even in a
child agent. For finite work the receipt points to the automatic completion
notice rather than asking the model to start a wait for every receipt. The model
can continue independent work or wait for that notice before collecting; use
`tasks status` to inspect work without consuming its result.

In a child agent holding requests, ending the turn is its answer. For finite
work, the receipt says the answer to request `#N` is sent when the turn ends
and to collect the task first. A not-ready collect says the request stays open
while the task runs, so the agent may end its turn and answer after the notice ([agents](agents.md#a-request-waits-for-the-task-its-turn-waits-on)).
The root and human turns keep the wording above.

A blocking `tasks collect` waits for the named task's final result by default.
An optional nonnegative `wait_ms` limits only how long it observes, not how long
the work may run. `now: true` is immediate (also when `wait_ms` is supplied), as
is `wait_ms: 0`. If the result is still pending when observation ends, collection
returns `{id, state, ready: false}` for the **original task**, not a new receipt.
It does not consume an outcome or suppress its later completion notice. Queued
input never ends the wait, and collection itself creates no new task. Waiting
uses versioned state notifications, not polling. Result consumption stays atomic
and suppresses the collected operation's redundant notification. Collecting a
background task again returns the same result. Successful model-facing ordinary
text gets a line saying it was collected before; failures, programmatic values,
declared JSON and raw text bodies are unchanged. A
model that retries a collect, typically after a failed result it took for a
transient error, gets the answer it needs rather than a second error about
collection itself. Only visible (background) tasks keep that
copy; inline foreground work is forgotten once answered. Explicitly
interrupting collection cancels the observer, not the background task it observes.

Completion or failure queues a runtime-authored user message naming the scoped task handle,
tool, and final state while the session is still running. A one-shot run does
not wait for later notifications after its root and child turns are finished.
The message does not copy process output; the
model retrieves the bounded, typed result through `tasks collect`. If the model
already collected the result when its marker reaches a boundary, no notification
is delivered.

Completion enters the core-owned agent inbox as a structured task marker. At
the next delivery boundary, adjacent completion markers are combined into one
user message without crossing intervening accepted messages. The boundary is after
all tool calls from the current provider response have results and before the next
provider request, so that request carries both the tool results and the
notification. Explicit background receipts count as results; those operations
need not all have finished. Foreground work and blocking collection must settle
before that boundary opens. A response with no
tool calls checks the inbox before becoming idle. The notification starts a model
turn when idle, is a durable conversation item, and is written to the session like
any other user turn. See [`input.md`](input.md).

**implemented.** The TUI consumes task display events during active turns and
compaction as well as while idle. A completion is shown when it arrives, not
saved until the final answer. An unfinished streamed block is allowed to finish
first so an asynchronous aside cannot split Markdown or a reasoning line.
Display events are independent of model notifications: collecting a result
suppresses a redundant notification to the model, not the task's visible
completion.

---

## edit

Replace exact text in a file.

### Why this shape

The model has just read the file. Asking it to reproduce a fragment of what it
read and say what that fragment becomes is the cheapest correct instruction it
can give: no line numbers to drift, no diff syntax to malform, no rewriting of
untouched code.

The cost is that reproduction must be exact, and the common failure is that it
is not — an indentation guess, a smart quote, a CRLF. Everything below exists to
make that failure either impossible or legible.

### Steering the model towards it

**implemented.** Measured over 804 recorded sessions, models made about as many
file changes through `bash` (python `str.replace` scripts, `sed -i`, `perl -pi`,
heredocs) as through `edit`. The scripts mostly re-implement `edit` — asserting
a unique match before replacing — and do so to save round trips: half touch
several files at once and many chain the build (`… && cargo test`). The model did
not know that `edit` calls in one response, followed by a build, already run in
order, and the prompt named only `bash`.

So the default system prompt says to prefer `edit` (and `write` for new files
or full rewrites) unless there is a good reason not to, and that several `edit`
calls plus a build in one response run in order with the build seeing the
result. `bash` stays allowed when it is clearly the better tool: a mechanical
rename across many files, a generated change. A python, perl or node one-off
that replaces text is named as `edit` done worse. Where the
[`script` tool](scripting.md) is registered, the prompt prefers it over ad hoc
python or node scripts through `bash` for chained or computed work. The
`edit` description adds that several files are one call per file in one
response.

### Interface

```json
{
  "path": "src/main.rs",
  "edits": [
    { "old": "fn a()", "new": "fn alpha()" },
    { "old": "a();",   "new": "alpha();", "replace_all": false }
  ]
}
```

- `path` — absolute, or relative to the session working directory.
- `edits` — one or more replacements. **implemented**.
- The flat form stays accepted and folds into a one-element `edits` array. Some
  models also send `edits` as a JSON *string* rather than an array; parse it
  rather than spending a round trip on the error. **implemented**
- `replace_all` is per edit, for renames where uniqueness is the wrong
  requirement. Default false. **implemented**
- `patch` — instead of `old`/`new`/`edits`, a patch body in a format models
  were trained on; then `path` is optional. Only the `exact-feedback`
  strategy has this argument. See [patches](#patches). **implemented**

### Strategies

**implemented.** `tools.edit.strategy` chooses between two designs, each
owning its documentation, its arguments and its result and error text
([tools](tools.md#strategies)); a reload applies at the next model step.

- `exact-feedback` (default): the [result](#result) shows the changed lines,
  text that is not in the file may still match with its indentation shifted
  ([matching](#matching)), a miss names the nearest match ([errors](#errors)),
  an ambiguous match lists the lines of its matches, and `patch` is accepted.
- `exact`: what `edit` was before the feedback: the result is the summary line
  alone, a miss is `` `old` not found ``, an ambiguous match gives only the count,
  and there is no `patch`.

Matching is the same exact substring matching in both; only `exact-feedback`
adds the indentation-shifted layer. They are kept side by side to be compared
per model and benchmark arm, not for compatibility.

### Patches

**implemented** (`exact-feedback` only). Measured in the edit-format
micro-benchmark (`evals/edit-formats` on `research/edit-formats`), frontier
models write Codex's `apply_patch` and aider's SEARCH/REPLACE blocks about as
reliably as `old`/`new`, and Codex-trained models reach for `apply_patch`
unprompted. `edit` accepts both in `patch` and converts every hunk or block
to an exact replacement of a span of the file, so atomicity, the result
excerpt and the errors are those of `edits`.

- **Codex `apply_patch`** (V4A): `*** Begin Patch`, then sections
  `*** Update File: <path>` (optionally `*** Move to: <path>`, then hunks
  introduced by `@@` or `@@ <line>` with `' '` context, `-` removed and `+`
  added lines, optionally ending `*** End of File`), `*** Add File: <path>`
  (`+` lines) and `*** Delete File: <path>`, then `*** End Patch`. Codex's
  lenient parser rules apply: CRLF, a heredoc wrapper, blank lines between
  sections, a missing first `@@`. A hunk's context and removed lines are
  searched after the previous hunk, with Codex's fallbacks: exact, then
  ignoring trailing whitespace, then surrounding whitespace, then with
  typographic dashes, quotes and spaces folded to ASCII. Unlike Codex, which
  takes the first match, more than one match at the first level that has any
  is an error listing the lines; an `@@ <line>` (itself required to match
  once) is how the format disambiguates, so a hunk after one takes the first
  match after it. Context lines keep the file's text, so a whitespace-tolerant
  match does not rewrite them. They keep their line endings too; an added line
  takes the ending of the line it replaces, or else of the line before it,
  whether the file ends in a newline is unchanged, and a BOM is not part of
  the first line. A hunk
  with no old lines inserts after its `@@` line, or at the end of the file.
  A trailing blank context line that does not match is dropped, as Codex does
  (a blank line to remove must be there). A patch that would write a file and
  another one inside it is refused.
  `Add File` and `Move to` refuse destinations already present during planning.
- **SEARCH/REPLACE blocks** (aider): an optional file name line and fence,
  `<<<<<<< SEARCH`, the exact lines, `=======`, the new lines,
  `>>>>>>> REPLACE`. A name applies to the blocks after it. Each SEARCH text
  is an exact substring that must occur once in the file as it was read (not
  in the result of the previous block, unlike aider), or, found nowhere
  exactly, may match once with its indentation shifted, as `old` may
  ([matching](#matching)); line endings follow [encoding](#encoding). An empty
  SEARCH appends to an existing text file, or creates one only if the read
  reports that it is missing and nothing, not even a dangling symlink, is at
  its path. Other read errors, including invalid UTF-8 and
  permission denied, abort the patch.

One call may touch several files. All reads, destination checks and hunk
resolution happen before any writes; a failure during planning changes nothing
and names the file and, where applicable, the hunk (`m.py: hunk 2: …`,
`SEARCH/REPLACE block 3: …`). An error while applying a plan reports which paths
were already changed. Local and SSH patch creation is exclusive. The sandbox
uses a no-follow entry probe (on old guest daemons, this falls back to `stat`
on the guest daemon’s PATH). It only rechecks absence before writing, so it
cannot protect against a concurrent creator between the check and the write.
No patch locks the filesystem.

With `path`, every file the patch names must be that file (or a path it ends
with), and blocks that
name no file apply to it; without `path`, every block must name its file. A
file named twice is refused. The result is one entry per file: the edit
summary (`… from 2 hunks, at lines 4, 17`) with its excerpt, `created …`, or
`deleted …`. A single-file patch renders as a diff of its hunks.

### Matching

Layered. Each layer only runs if the one above found nothing.

1. **Exact.** Substring of the file, byte for byte but for line breaks
   ([encoding](#encoding)). **implemented**
2. **Indentation shifted** (`exact-feedback` only, not with `replace_all`).
   **implemented.** `old` matches a run of whole file lines once their common
   leading whitespace is removed from both: every non-blank line differs from
   the file by the same leading whitespace (a uniform offset), and the
   relative indentation is identical, character for character. Blank lines
   match blank lines. As with an exact `old`, a first line without
   indentation may start mid-line and a last line may end mid-line. The
   offset may change the kind of whitespace (`old`'s 4 spaces where the file
   has a tab), but relative indentation is never converted between tabs and
   spaces: that would be a guess about tab width.
   `new` is re-indented the same way: `old`'s common indentation becomes the
   file's on every non-blank line, so its relative indentation is kept. That
   requires every non-blank line of `new` to start with `old`'s common
   indentation. If one is shallower (a line at column 0 included, whichever
   way the offset goes), it cannot be shifted consistently with the rest:
   kept in place it would detach the lines after it from their block, moved
   by part of the offset it would change the structure. Then nothing is
   applied, and the miss is reported as usual, its first sentence adding that
   the shifted match exists and that `new` has a line shallower than old's
   indentation (for a SEARCH/REPLACE block: the REPLACE text has a line
   shallower than the SEARCH text's indentation). There is no special rule for column 0. Lines compare without their line endings, so an
   `old` written with `\r\n` matches too, and a CRLF file gets CRLF lines. The offset is reported in spaces only when both
   indentations are all spaces; otherwise the note names both.
   Exactly one such region is applied, and the result says so on the line
   after the summary: `` `old` matched with its indentation shifted by -2
   spaces: the file has 8 spaces where it has 10 spaces; `new` was re-indented
   the same way ``. Two or more regions apply nothing: the error names the
   count and their lines.
   Measured on recorded benchmark sessions (DeepSeek-V4.1-Flash, gpt-6.2-sol,
   Sonnet 5.6), 132 misses were exactly this, almost all with `old` 2 or 4
   spaces deeper than the file, as copied from a script result that renders
   file text indented inside a YAML-like block. The nearest-match error
   already named the offset and models corrected `old` (124 of 132), but at
   the cost of a model step each, and in `script` the miss aborts the rest of
   the script. A uniform offset with identical relative indentation leaves no
   doubt about which text was meant; a non-uniform one is still a miss.
3. **Normalized.** Retry with both sides put through the same normalization:
   NFKC, trailing whitespace stripped per line, smart quotes → `'` and `"`,
   the unicode dash family → `-`, non-breaking and typographic spaces → space.
   These are the characters a model silently "corrects" while reproducing text.
   **intended**

Exact matching (layer 1) is substring, not line-anchored: `old` need not start
at a line boundary, and a partial indent matches the tail of a deeper one. This
surprises people; it is a substring replace with a uniqueness check, and the test named
`matching_is_substring_not_line_anchored` pins it.

If layer 2 or 3 matched, say so in the result — `matched with its indentation
shifted …`, `matched after normalizing unicode`.
A fuzzy match that reports itself as exact is how a file quietly loses its
typography.

Only the **lines a match touches** may be written in normalized form. Untouched
lines keep their original bytes. Otherwise one fuzzy match rewrites the
punctuation of the whole file.

### Rules

- `old` must be **unique** unless `replace_all` is set. Two matches is an
  error naming the count, not a guess; overlapping matches count (`ana` is
  twice in `banana`). `replace_all` replaces the non-overlapping matches from
  the start. **implemented**
- `old` must not be empty. `"".matches(s)` hits between every character, so an
  empty `old` would splice `new` through the entire file. The model wanted
  `write`. **implemented**
- `old == new` is an error. **implemented**
- A result identical to the original is an error, even when a match was found —
  it means the edit did not do what the model thought. That includes a batch or
  a patch whose changes cancel out; a `Move to` may leave the text as it is.
  **implemented**

### Batching

**implemented.** Every `old` is matched against the **original** file content,
never against the result of an earlier edit in the same call. The model planned
all the edits from one read; matching incrementally would require it to predict
a file state it has never seen.

Application order is therefore back to front — sorted by match offset,
descending — so that a replacement which changes length cannot invalidate the
offsets of edits not yet applied.

Two edits whose matched spans overlap is an error naming both indices. The
result would depend on application order and neither answer is what was meant.

### Atomicity

**implemented.** Validate every edit, then write once. All of them land or none do.

A partially applied batch is worse than a rejected one: the file no longer
compiles, and the model has to work out which of its own changes survived. Every
validation and pre-write error path in this tool must leave the file
byte-identical to what it was. The existing tests assert this for the
single-edit case by comparing file contents after each refusal, and the batch
tests do the same.

For the final write itself, the local computer replaces single-link,
caller-owned files atomically through a synced temporary file and rename that
carries the target's group, mode and extended attributes (POSIX ACLs, security
labels, `user.*`), leaving the target byte-identical on write errors. When
atomic replacement cannot preserve identity or is refused — hard links, foreign
owners, a group, mode or extended attribute the temporary file cannot take, a
parent
directory that denies temp-file creation (`EACCES`, `EPERM`, `EROFS`), or a
refused rename (`EBUSY` such as a bind-mounted file, `EXDEV`, or directory
permission/read-only refusals) — it falls back to an in-place overwrite
(`set_len(0)`, write, fsync), so a mid-write I/O error (`ENOSPC`, `EIO`, quota)
on those fallback paths can leave the file truncated or partial. (For the guest
computer's buffered stream rewrite and unwritable-directory exception, see
[compute](compute.md#protocol-and-transport).)

### Encoding

**implemented.** Bytes a call does not replace never change: the file is not
normalized, so mixed line endings and a BOM stay as they are.

Without some help a model's LF `old` never matches a CRLF file for any fragment
spanning a newline, and the tool reports "not found" on text the model can
plainly see. So a line break in an `old` (or SEARCH text) written without `\r`
also matches `\r\n`, and the line breaks of `new` then take the endings of the
text it replaces: lines `new` keeps at the start or end of `old` keep their own,
others take them in order, and where nothing replaced has a line break, that of
the line. An `old` containing `\r` is matched byte for byte, and when either
side contains `\r`, `new` is written as it is. These two rules are the exact
match's: an indentation-shifted one ignores line endings and writes the file's.
Line endings are read from the file, not the platform.

### Result

**implemented** (`exact-feedback`; `exact` returns the summary line alone).
A successful edit's result is the summary line (`edited
src/main.rs (1 replacement at line 42)`, see [presentation](#presentation)),
then the changed regions of the file as it now is, numbered in `cat -n` style
(`<line>\t<text>`, numbers right-aligned): every line a replacement produced
plus three unchanged lines either side, overlapping regions merged, `…` where
lines are skipped. An edit that matched only with its indentation shifted
([matching](#matching)) adds one line after the summary, before the excerpt:
`` `old` matched with its indentation shifted by -2 spaces: … `new` was
re-indented the same way `` (in a batch prefixed `edits[1]: `, for a SEARCH
block `SEARCH/REPLACE block 1: the SEARCH text …`). A replacement of more
than twelve lines shows its first six and last three; the excerpt shows at most 60 lines (then `… (N more lines not
shown)`), each clipped at 200 characters.

Measured on Terminal-Bench, models read a file back after a quarter to a third
of their mutating steps (`nl -ba … | sed -n`) to check what an edit did and where the
surrounding code now sits; a bare `edited X` gave them no other way to know.
The excerpt answers that inside the same result, so a correct edit needs no
second step, and the numbers locate the change for the next one. The model
wrote the new lines itself, so a long replacement shows only its ends: what it
needs is where they landed and what surrounds them.

### Errors

Tool failure is data. Every message says what was wrong and what would fix it:

- not found → name the file and that the match must be exact including
  whitespace; then, with `exact-feedback`, the nearest match (**implemented**): the window of file
  lines, as many as `old` has, most similar to `old`, by a per-line score
  (exact or a substring at `old`'s ragged first and last line; equal up to
  surrounding whitespace; equal up to all whitespace; else character-bigram
  similarity). Its line range, one note per differing line (at most six) naming
  the difference — indentation (`the file has 4 spaces where old has 1 tab`),
  trailing whitespace, whitespace inside the line, CRLF line endings, or the
  changed span (`the file has \`1\` where old has \`2\``) — and the window's
  lines numbered as in the result (only the differing ones when `old` is over
  ten lines), so `old` can be corrected from the error without a re-read. When
  no window scores at least half, the error says nothing in the file is
  similar (the wrong file, or text that was never there). The search is
  skipped beyond four million line comparisons. It only reports: nothing
  is applied from the nearest match; only layer 2's uniform shift applies.
- ambiguous → the occurrence count, with `exact-feedback` the lines of the
  matches (the first ten), and that more context or `replace_all` resolves it;
  for an `old` found only with its indentation shifted, the count and lines of
  those regions, and that the file's indentation and more context resolve it
- batch failures → which index, `edits[2]`, not "an edit"

### Rejected: hash-addressed lines

Prefixing every line with a content hash on read, and editing by hash range,
removes reproduction entirely. Measured gains concentrate in weak models
(GPT-5.2 Codex: +4.6 points; Grok Code Fast: tenfold, from a base where the
patch format was collapsing), and the read-side token cost — four characters on
every line of every read — is not measured by anyone advertising it.

We run frontier models, where the gain is smallest and the format is furthest
from training data. Revisit if our own measured edit failure rate justifies it.
Sessions record every tool result with `is_error`, so that number is available
without guessing.

---

## read

**implemented.** Text files return the exact UTF-8 substring, with no line-number prefixes or
truncation prose in the content. BOM, CRLF, terminal newline and its absence are
preserved. Optional `offset` (1-based, clamped up from 0) and `limit` select lines
by their original byte spans. A terminal LF ends a line, not an extra empty one.
Zero limit, empty files and offsets past EOF return empty content distinguished
by explicit read metadata, not substitute prose.

Returned text is capped at `tools.read.max_bytes` (default 150,000) bytes on a
UTF-8 boundary, without splitting a CRLF pair. The cap is managed
configuration carried in the catalog snapshot: a read uses the cap of the
snapshot its call was routed through. A conversation takes up its own accepted
settings at the next snapshot; that does not change any cap in another
conversation. A zero value is rejected with the last accepted cap kept. Read
metadata records the resolved path, total file bytes/lines,
starting line, half-open returned byte range, the selected range's end before the
cap, and whether the result was truncated. This metadata survives settlement,
nested calls, task collection and journal replay. An incomplete read must never
be presented as complete; byte/large-line continuation remains a separate future
capability.

The authoritative result body is stored once with an explicit encoding kind:
ordinary text, declared JSON, or raw text. Display formatting is frontend-owned.
Model request projection may encode result metadata separately from raw content;
that projection never rewrites the durable body or the value scripting consumes.

PNG, JPEG, WebP, and GIF files are detected by their magic bytes, not their
extension. `read` returns a short textual description and attaches the image as
one `Done.images` entry, allowing the provider adapter to place the image in the
next multimodal model request. `offset` and `limit` have no effect on an image.

Image files up to 20 MB are attached as they are; anything larger is refused,
since that bound is on decoding work. What reaches each provider is fitted to it
by the agent, as for every tool ([images](#images)). The file on disk is never
changed.

`read` presents itself like an exploring shell command, as one `Read path:range`
heading with the number of lines returned. Frontends may draw line-number gutters
from the range metadata, never by rewriting the canonical text. An image read
keeps its one-line description.

## write

**implemented.** Writes a whole file, creating parent directories, overwriting
completely. Reports byte length.

On the local computer, new files are created directly (and removed if writing
fails). Existing single-link files owned by the current user are
replaced atomically through symlinks via a synced temporary file and rename that
carries the target's group, mode and extended attributes (POSIX ACLs, security
labels, `user.*`). When the resolved file has additional hard links, is owned by
another user, has a group, mode or extended attribute the temporary file cannot
take, sits in a directory that refuses temporary files (`EACCES`, `EPERM`,
`EROFS`), or refuses rename onto the target (such as a bind-mounted file failing
with `EBUSY`, `EXDEV`, or directory permission/read-only refusals), the local computer falls back to a non-atomic in-place
overwrite (`set_len(0)`, write, fsync), which can leave a partial file on a
mid-write error. See
[compute](compute.md#protocol-and-transport) for the guest computer's write
semantics.

`write` is the right tool for a new file or a full rewrite; `edit` is the right
tool for a change to an existing one. A model reaching for `write` to make a
small edit is destroying the parts of the file it did not think to reproduce.

**implemented.** `tools.write.existing` says what an overwrite reports.
`warn` (default): when `write` replaces an existing UTF-8 file of at least ten
lines and more than four in five of its lines survive (a line diff), the write
still happens, and the result adds how many lines the file kept and how many
were removed and added, and that `edit` would have sent only those; a write of
identical content says nothing changed. The file is read before the write only
in this mode. `allow`: the byte count alone. The model learns the cost of the
habit where it pays it, without a refusal that would cost a round trip.

## bash

**implemented.** Runs a command in a Bash login shell in the session working
directory, returns stdout and stderr combined. For local calls, the shell reads
the command from an inherited descriptor, not its argument list, so process
searches like `pgrep -f` do not match the shell on the text it is running. No
file holds the command: a missing, read-only or full temporary directory does
not stop it from running. On Linux the descriptor is a `memfd`; on macOS, or
where `memfd` is refused, a pipe. A shell that cannot read the whole command
runs none of it and exits 125. An elevated command is the exception: it stays in
the broker's arguments, because the authentication prompt shows those and the
user must see what they approve, so a process search in it can match its own
shell. On the first
ordinary bash call, the CLI asks the user's shell (named by `SHELL`) for its
interactive login `PATH`, falling back to the inherited `PATH` if that fails.
Every bash-tool clone shares that one answer. The lookup is lazy so shell
startup files do not delay a session that never needs bash, while commands
still receive Fish-, Zsh-, or other user-shell-specific paths. Bash restores that value after its own login
files run; tool commands still run in bash. Elevated commands retain the root
login shell's `PATH` rather than trusting user-writable directories as root.

- stdin is `/dev/null`. Inherited stdin means a command that reads it hangs the
  agent forever.
- Without `timeout_ms`, Bash sets no execution deadline. Only a direct,
  non-elevated foreground command has a 120 s handoff timer. If still running
  or queued then, it becomes a background task and the call returns its receipt
  as if started with `background: true`. A script awaiting Bash always gets
  the command's result, not a receipt. The script has no handoff timer: only
  eligible human input can [hand it off](scheduling.md#foreground-background-and-wait-deadlines),
  without changing its deadline or interrupting the nested wait.
- A command is done when its shell exits. If something it started (a server, a
  daemon, a `&` job) still holds stdout or stderr, the call waits 2 s more for
  output, then returns what it has with a line saying the rest is not shown
  and that process was left running. On Linux, a supervised command (below)
  that ended on its own keeps waiting, up to 60 s more, while nothing holds its
  output pipes for writing: what is left is only bruh's own pumps copying what
  it wrote, or the reading catching up, on a busy machine. That is part of the
  result, not something left running; the wait ends as soon as the copying
  does. While only that copying is left, from the shell's end on (the 2 s
  drain included), the command's deadline does not stop it or call it timed
  out; something left running that holds the output does not hold the
  deadline off. The pipe is still read, into nothing, so its writes do not
  fail. A finished command's process group is released, not killed: what it
  started on purpose outlives the call.
- With `timeout_ms`, that is the command's deadline and there is no timed
  handoff. A command past its deadline is an error, not a hang: its process
  group is killed, and the error carries the output captured until then,
  ending `(timed out after Nms and was stopped)` where a non-zero exit ends
  with its code. How far a command got is what the next attempt needs. If
  something that left the group still holds the output pipes open, it is let go
  after the same 2 s drain, and the error says it was left running.
- With `detach: true`, a local Unix launch starts the command in a new OS
  session and returns immediately once the shell was spawned. It is not a
  bruh task: it survives bruh's shutdown and is not collected or cancelled
  through `tasks`. The result gives its process group ID and how to stop it
  (`kill -- -PGID`). It does not report command exit or service readiness;
  verify readiness separately. Standard input, output and error are connected
  to the null device; redirect output in the command if a log is wanted. This
  option cannot be combined with `background: true`, `timeout_ms` or `sudo: true`,
  or used on a routed remote computer. It does not replace a service manager.
- Non-zero exit is an error carrying the code, with the output. SIGKILL is
  named, whether the shell was killed (`(killed by SIGKILL)`) or reports a
  command killed by it (`(exit 137, killed by SIGKILL)`); another signal reads
  `(killed by SIGSEGV)`. When the OOM killer killed a process of bruh's cgroup
  while the command ran (Linux, where the count is readable), the ending adds
  `; likely out of memory: the kernel's OOM killer killed N process(es) while
  it ran`, whatever the status: a build whose compiler was killed exits with
  its own code. The count is the cgroup's, so a concurrent kill elsewhere in
  it reads the same; hence "likely". A command's processes are the OOM
  killer's first choice over bruh ([lifecycle](lifecycle.md#out-of-memory-the-command-dies-not-bruh)).
- A call with secrets in its command is the exception to what follows: it has
  no supervisor and no spool ([secrets](secrets.md)). It runs on pipes, is
  stopped by a suspend, and after a restart is answered as lost, a background
  one too.
- A supervised local command with a durable spool is *detached*
  ([RFC 0035](../rfcs/0035-durable-execution.md), effect class `Detached`).
  A small `sh` supervisor leads its process group and writes into a spool
  (`stdout`, `stderr`, `pid`, and `exit` when it ends; see `bruh_core::spool`).
  A direct foreground call uses `<journal>.calls/<call dir>/`. The directory
  exists before the process does: if a durable spool cannot be created, the
  command is not run and the call fails saying so. (A temporary spool, below,
  only saves output: without one the command runs on pipes.) The supervisor
  sets up the spool and then
  becomes the login shell (`exec`), so the shell still leads the process group
  and `$$` is the group id; the command runs in a subshell of it, which records
  its exit status when it ends. The output reaches the files through two `cat`
  pumps on named pipes, so it still ends when nothing holds the pipe, and a
  command's `ulimit -f` does not reach it. The tool reads the output by
  tailing the files, and the result is the one pipes would give (same cap,
  spill, exit reporting, timeouts and hand-off to a task), with these
  differences: the command is a subshell (`BASH_SUBSHELL` is 1, a syntax
  error anywhere in it stops it before its first command), and a command killed
  by a signal reads `(exit 128+N)` rather than `(killed by SIGNAME)`. Called
  again with a call id whose spool exists, the tool runs nothing: with an
  `exit` file it returns the recorded result; with its supervisor still
  alive it waits for it and returns its real result; with neither it returns
  an error saying the command was cut off, may have partly run, and where its
  output is. Linux checks that the supervisor's command line names the spool.
  macOS checks only that the recorded process group exists: if the operating
  system reused the group ID, reattachment can wait on and signal that other
  group. A supervised call that is cut off is never run twice. Sudo and
  `detach: true` calls have no supervisor and only ever report "cut off".
- On Linux, an agent with a session journal gives each supervised local Bash
  job nested in `script` its own `<journal>.calls/.job-<key>/` spool. Whether
  the script awaits or starts it, the agent must acknowledge the journaled
  `TaskStarted` before launch or receipt. The job can survive daemon suspend;
  recovery reattaches by its original handle and spool, including with an
  explicit `computer: 'local'`. A missing spool means loss, never a relaunch
  or replay of the script. Remote commands, commands with withheld output,
  `sudo` and `detach: true` never get a nested job spool. On macOS, nested
  supervision uses temporary spools. Without a journal all supervised commands
  use temporary spools. Their groups remain attached and stop on suspend.
- A direct background command (`background: true`) does not use its
  call's spool, which is collected once the receipt is journaled: it uses
  `<journal>.calls/<call dir>.task/` (`<call dir>` is the call id as its own
  spool names it, with every byte but `[A-Za-z0-9_-]` escaped as `%xx`), so a
  restart reattaches the *task* by running the call again. A command moved to
  the background after its foreground wait keeps its call's spool, which is
  not collected with the call's result while its task is open. Only local
  execution is detached: `bash` routed to a remote computer is effectful. Spools stay
  until `spool::collect` removes those of answered calls and
  `spool::collect_dirs` those of settled tasks (again with a later batch, or
  when the journal is next replayed, if the command was still being stopped),
  or the session is deleted (`spool::remove_all`). Whether a bruh exit leaves the group running is
  [lifecycle](lifecycle.md#detached-commands).
- A pipeline stage killed by a signal is reported, for local commands. Without
  `pipefail` a pipeline's status, and `$?`, are its last command's, so
  `./crashes | tail` succeeds and bash prints nothing about the crash; a model
  reading such a call sees a program that works. The shell therefore records,
  from `PIPESTATUS`, every stage but the last that ended with 128 + a signal
  number, and the result begins with `(a command in a pipeline ended with a
  signal's status: command 1 of 2, status 139 (SIGSEGV). …)`, first so no
  truncation hides it. The note says *status*: a program that exits 139 on
  purpose reads the same. The exit status is unchanged: the command ran as
  written. SIGPIPE is not reported, because it is how a producer ends when its
  reader stops (`| head`), and nothing is reported under `pipefail`, where
  the status already shows it. The records come from a DEBUG trap, which runs
  before each of the command's top-level commands, and an EXIT trap for the
  last pipeline. Both preserve `$?`, `PIPESTATUS` and `$_`, use only
  `__bruh_`-prefixed names, and keep their own lines out of an `xtrace` on
  stderr (not out of one sent to another `BASH_XTRACEFD`). If the trap cannot
  redirect stderr, it skips the check and disarms the DEBUG trap rather than
  stopping the command. The record is written from a subshell so a write
  failure (including a file-size limit) cannot terminate the caller. Recording
  can generate extra `SIGCHLD` events. A DEBUG trap makes
  bash several times slower per command, so it removes itself after the first
  1000 top-level commands; a tight loop then runs at full speed and the EXIT
  trap still checks the last pipeline. So that the EXIT trap sees that pipeline,
  a watched command without a supervisor (secrets in its command, or a temporary
  spool that could not be created) also runs in a subshell: `BASH_SUBSHELL` is 1,
  and a syntax error anywhere in it stops it before its first command. Only the
  shell that installed the traps
  records, through a file bruh created and reads back by descriptor, so a
  subshell that inherits them (`set -T`) and outlives the call writes nothing.
  Not watched: pipelines in functions, subshells, `&` jobs and scripts the
  command runs (unless `set -T` carries the trap into a function), pipelines
  when `FUNCNEST` is set (the recorder itself uses a function frame), a trap
  that login files already set (it is kept), commands that set their own
  DEBUG or EXIT trap (theirs replaces the watch), elevated and detached
  commands, commands routed to another computer, and Bash before 4.2 (including macOS's
  `/bin/bash` 3.2). The note names at most three stages and counts the rest,
  so it adds a few hundred bytes to the 60 KB cap. In `script`, the note is
  part of the result text: `bash()` then returns a string rather than parsed
  JSON, and a spilled result read back whole keeps the note in front.
- Empty output is reported as `(no output)`, never as an empty string.
- Capped at 60 KB for the model. Output beyond 60 KB streams directly to a new
  owner-only file on the controller, up to a 64 MiB combined stdout+stderr
  ceiling. Within that ceiling, the whole output is saved and the truncation
  marker gives its path and says it is on the controller, since a routed `bash`
  may have run elsewhere. If combined output exceeds 64 MiB, the command's
  process group is killed immediately, the captured prefix is saved to that
  file, and the call returns an error reporting the limit and path. The same
  spill helper caps oversized MCP results.
- When the host has a usable native elevation backend, the schema also advertises
  optional `sudo: true`. It runs the entire command through that backend and is
  foreground-only. Authentication belongs to sudo/polkit; bruh never handles a
  credential. Hosts without a verified backend do not advertise the field, and
  the tool rejects it if it nevertheless arrives.
- `BRUH_SESSION` is the absolute path of the journal of the agent whose call
  started the command: the root's journal for the root, its own journal for an
  agent the root created ([agents](agents.md#persistence)). That holds however
  the command runs: in the foreground, with `background: true`, or as a call
  nested in a coordinator such as `script`. An agent without a journal
  (`--no-session`) runs commands with `BRUH_SESSION` removed, so a value
  inherited from an enclosing bruh never names someone else's journal. An
  elevated command gets the same value, set by its shell, since elevation
  backends such as pkexec reset the environment. A command routed to another
  computer does not get it: the path names a file on the controller.

Local commands also receive the invocation's `BRUH_SCRATCH` when its session
has a scratchpad; unavailable scratch removes an inherited value. Controller
scratch paths are not exported to remote commands. Local Bash overflow uses the
scratchpad's `outputs/` when available, falling back to temporary spill storage
otherwise; see [session scratchpad](scratchpad.md).

Search is `bash` running ripgrep. There is no separate grep tool and there does
not need to be: what a command read and searched is drawn from the command
itself ([Shell commands](#shell-commands)).

Unless explicitly detached, the command leads its own process group, owned by a
`process::Group` taken before `child.wait()` and the stdout/stderr pipe capture
tasks run: a timeout, exceeding the 64 MiB output ceiling, a cancellation or
its agent's shutdown
reaches everything it started. See [lifecycle](lifecycle.md).
