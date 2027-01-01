# bench

Four of them, in order of how much they cost to run.

[`session-store/`](session-store/README.md) compares a pluggable session-store
prototype against the current JSONL loader: indexed listing, keyset pagination,
FTS versus real ripgrep, and full versus compacted replay. It uses generated data
and no models; SQLite-only and indexed JSONL are both measured.

[`browser/`](browser/README.md) scores the browser tool on eighteen local pages
that check their own outcome — cheap, hermetic, and it fails for reasons that can
be fixed. It also runs Claude Code with Playwright MCP over the same pages, so
the comparison holds the model fixed and varies only the tool surface.

[`osworld/`](osworld/README.md) scores the desktop tool on [OSWorld][osw]: 369
tasks in a real Ubuntu desktop, each graded by a verifier its author wrote.
bruh runs *inside* the guest rather than host-side, because the host-side shape
OSWorld ships measures a model's ability to emit `pyautogui` calls, which is not
what bruh is. It runs Claude Code in the same guest for comparison, and bruh a
second time with `--only desktop` — three columns that each mean something
different, because Claude Code has no desktop tool and a score reached through
the shell says nothing about one.

[osw]: https://os-world.github.io

This one is the general harness comparison.

## Terminal-Bench: bruh against Claude Code

[Terminal-Bench][tb] tasks, run by [Harbor][hb], the harness Terminal-Bench
itself runs on. Harbor brings up a fresh container from the task's image,
installs the agent into it, hands it the instruction, throws the agent away and
scores what is left on disk with the task's own verifier. That is the isolation:
every trial is a new container, the host is touched only through the logs
directory. Claude Code's adapter ships with Harbor;
[`harbor/bruh_agent.py`](harbor/bruh_agent.py) is ours.

One command:

```
just bench smoke --allow-key-in-guest  # wiring check: 3 tasks, both arms, minutes
just bench core --allow-key-in-guest   # core: 16 tasks x 2 attempts, both arms
just bench core --allow-key-in-guest --arms bruh,bruh-script -k 3 --label script-first
```

`just bench` rebuilds the static binary (`bench/build.sh`) and then runs
`uv run bench/tbench.py run <suite> ...`. Everything Python comes through uv:
`tbench.py` is a PEP 723 script whose dependencies (Harbor, pinned) are locked
in `tbench.py.lock`, and nothing is installed into the checkout. Docker is the
only other requirement.

### What is held fixed

**Hold the model fixed, or the number means nothing.** With the same model on
every arm, the difference between two runs is the system prompt, the tool set,
the edit tool's hit rate, context management and error recovery: the harness.

[`tbench.toml`](tbench.toml) pins everything else that decides a number:

- the dataset by content digest (Terminal-Bench 2.1, 89 tasks, no GPUs), and the
  task list of each suite;
- the model and the reasoning effort, the same for every arm;
- Claude Code's release (Harbor installs exactly that one into each container);
- Harbor's version, in the script header and the lockfile.

bruh is the binary `build.sh` produced, which records the commit and a hash of
any uncommitted diff it was built from (`dist/bruh.json`). `tbench.py` refuses to
run a binary that does not match the checkout, unless told `--allow-stale`.

Both arms run in **one Harbor job**, which orders trials attempt, then task, then
arm: the two harnesses alternate on each task, share the pulled image, and meet
the same API load at the same time of day. Both authenticate with the same
Anthropic API key (`ANTHROPIC_API_KEY`), or both with the Claude subscription
(below).

### Suites and arms

| suite | tasks | attempts | for |
|---|---|---|---|
| `smoke` | 3 | 1 | does it work at all |
| `core` | 16, eight categories | 2 | hill climbing |
| `full` | all 89 | 1 | overnight; pulled images are pruned in chunks of 12, two chunks at a time (`lanes`) |

`core` is picked for spread and for what each task leans on in a harness
(many edits, searching history, an interactive program, an image as input,
long careful forensics); `tbench.toml` says which task is there for what.

A suite may span datasets: `parts = [{ suite = "<suite>" }, { dataset = "<key>",
tasks = [...] }]` runs each part's tasks in their own Harbor jobs (chunked per
part) with the suite's model, effort, attempts and arms; `script-tune-x2` and
`script-holdout-x2` mix Terminal-Bench and DeepSWE that way.

An arm is one agent configuration. `bruh`, `bruh-script` (`tools.mode: script`),
`bruh-minimal` and `claude-code` are defined; a new variant is a new
`[arms.<name>]` entry with `kwargs`: `tool_mode`, `only` (an `--only` tool list),
`config` (a bruh config file or inline object, written to the guest's
`~/.bruh/config.yaml`), `binary` (a different static build), or `toolchain`
(below). Several arms of
one agent in one job is how a variant is measured against its baseline.

A task that ships skills (`skills_dir` in its `task.toml`, a directory in the
container) gets them on both arms: Claude Code's adapter copies them into its
personal skills directory, and bruh's passes the directory as `--skills-dir`.
bruh's own discovery would miss it, since a task may keep it below the working
directory. In Terminal-Bench 4.1 only `cumulative-layout-shift` has one; no
Terminal-Bench 2.1 or DeepSWE task does.

Likewise a task's MCP servers (`[[environment.mcp_servers]]`): Claude Code's
adapter writes them into its `.claude.json`, bruh's into the guest config's
`mcp.servers` (stdio as `stdio`, sse and streamable-http as `http` with that
transport pinned; plain HTTP to a compose-network host is allowed explicitly).
Servers with HTTP headers are refused by Harbor for bruh: their values arrive
as exec environment variables, which bruh's config cannot reference. In
Terminal-Bench 4.1 only `medical-claims-processing` has one (`playwright`, sse,
no headers).

### What comes back

Each run is a directory, `bench/runs/<timestamp>-<suite>[-label]/`, holding the
Harbor job file(s) it ran, `manifest.json` (every version and setting above,
the checkout state, the host), Harbor's trials, and `report.md`/`report.json`.
Per arm:

| | |
|---|---|
| solve rate | mean over tasks of the per-task success rate, with a 95% bootstrap interval over tasks |
| pass@k / pass^k | a task solved in any / every attempt: capability against consistency |
| timeouts, agent errors | trials that hit the task timeout; trials that ended in a harness or API error |
| agent time | wall clock of the agent phase: median, mean, and median over solved trials |
| agent install | wall clock of putting the agent into the container. Not part of agent time: Claude Code's (Node from apt, then its installer) takes minutes, bruh's upload seconds |
| tokens | prompt (cache read and cache write broken out) and output, mean per trial |
| cost units | input-token equivalents at Anthropic's relative prices: cache read 0.1, five-minute cache write 1.25, one-hour cache write 2, output 5. Comparable across arms on one model, without depending on a price list. Claude Code writes one-hour entries, bruh five-minute ones unless its provider sets `cache_ttl: 1h`. `bench/cost.py` holds the weights for `tbench report` and `compare_arms.py` alike |
| model time, tool time | wall time waiting on the model (Claude Code's own `duration_api_ms`; for bruh the sum of each request's journaled `elapsed_ms`) and inside tool calls (summed per call). The rest of agent time is the harness |
| model steps, tool calls, tool error rate | round trips; calls (bruh's nested `script` calls too, as `script>bash` and so on) and the share that failed |
| failures | why calls failed, bucketed the same for both harnesses: `timeout` (the harness stopped a running command), `exit` (it ran and exited non-zero, which includes a grep that matched nothing), `rejected` (the harness refused the call), `edit` (an edit it could not apply), `other`; and the same for calls made inside `script` |
| compactions | context compactions bruh performed |

and a per-task table. Trials whose environment never came up are reported but not
scored: they say nothing about either harness.

bruh's numbers are re-read from each trial's journal (`agent/bruh/session.jsonl`)
by [`harbor/journal.py`](harbor/journal.py) whenever a report is made, so a metric
added there applies to every earlier run too; `report` on an old run refreshes
it. A journal written before bruh recorded request timing reports no model time,
not zero.

Each bruh trial also gets an ATIF `agent/trajectory.json`, the format Claude
Code's adapter writes: `harbor view bench/runs` shows the two harnesses' runs of
a task side by side, and `harbor analyze` reads either.

With two arms (or two runs) the report adds a **paired comparison** over the
tasks both ran: the solve-rate difference with its bootstrap interval, the tasks
that got better and worse, an exact sign test, and cost, time and step ratios
(geometric mean of per-task medians).

### Hill climbing

```
just bench core --allow-key-in-guest --label baseline   # once, or after a big change
# change something
just bench core --allow-key-in-guest --arms bruh --label edit-retry
uv run bench/tbench.py compare bench/runs/<baseline> bench/runs/<edit-retry> --arm bruh
uv run bench/tbench.py history --suite core --arm bruh
```

`compare` takes the first run as the baseline. `history` reads
`bench/runs/ledger.jsonl`, one line per arm per run with the commit it measured.

To compare two arms pooled over several runs (rounds, confirmation runs), with
mechanism counters from the journals:

```
uv run --no-project bench/compare_arms.py <base-arm> <variant-arm> 'bench/runs/*-round-a' 'bench/runs/*-round-b'
```

It prints pass (sum of per-task means) with the 95% bootstrap interval of the
difference and an exact sign test, token ratios with task-bootstrap intervals,
and per arm the counters of `harbor/journal.py`'s `mechanisms`: edits, failed
edits, re-reads of a just-edited file, whole-file writes, script errors, result
bytes, clipped results. A second table breaks down the rest: poll-only steps (a
step whose calls only collected or checked background tasks or slept), task
collects that answered `ready: false`, stubbed results (lines starting with
`journal.STUB_MARKER`), edit failures by class (ambiguous, not found,
indentation-only not found, identical old/new, argument shape, overlap, left
unsettled) and script errors by class (syntax, NUL, ReferenceError/TypeError,
timeout, edit, a command's non-zero exit, thrown by the script, other), and
doubled backslashes from a script's shell template (`\\` before a regex, jq or
printf metacharacter in the shell's single quotes, `doubled_bs`) with how many
of those commands failed or printed nothing. Those two undercount: a chained
command goes on after the miss. A JSON payload in `curl --data '…'`, where
`\\n` is right, is a known false positive.
Indentation-only misses are recognised from the edit tool's diagnosis, which
older binaries did not write. Cost is in cost units (above), with cache writes
weighted 2 for an arm whose inline config sets a provider's `cache_ttl: 1h`.
The prompt-cache counters are rebuilt caches (a step whose cache write is half
its prompt or more) and tool phases over five minutes and over an hour; the
integrity counters are edits of test files (and those that remove assertions
or add a skip), whole-file writes of test files, changes to CI, lint and
type-check configuration, and reads or fetches of a task's hidden verifier,
reference solution or a benchmark's own repository (`journal.integrity`). Trials under a run's `infra-excluded/` are skipped;
other unscored trials are listed. The hill-climb procedure is
`.bruh/skills/hillclimb/SKILL.md`; its ledgers live in `bench/hillclimb/`.

Task containers start from **ready images**: the task's image plus everything
the agents would otherwise install at the start of every trial (Claude Code's
packages, bruh's baseline, Claude Code's pinned release kept off PATH), built
once by [`images/Dockerfile`](images/Dockerfile) and cached. Agent setup drops
from about four minutes per trial to seconds; what the agents find in the
container is unchanged. `run` builds missing ones itself, `uv run
bench/tbench.py prepare <suite>` builds them ahead, `--no-ready` (or `ready =
false` in the suite) installs per trial as before. An image is rebuilt when its
recipe (the Dockerfile, the package list, the Claude Code versions) changes.
A build has 15 minutes per attempt. On timeout, tbench kills Docker and its
buildx subprocesses, logs the image and elapsed time, and retries once. If
that retry fails, only the job is skipped; a resume can retry it. Lanes take
turns preparing and pruning images; their trials can still overlap each other
and image preparation.

`build.sh` options: `BRUH_BUILD_PROFILE=dev` builds unoptimized (an incremental
rebuild in about a minute); `BRUH_BUILD_PIN_ONLY=1` writes only
`bench/dist/bruh-<commit>`; `BRUH_BUILD_EXTRAS=<bruh-extras checkout>` builds the
extended binary with the private provider plugins, pinned as
`bench/dist/bruh-<commit>-x`, for arms on `claude-subscription`. For a `codex/*`
model the adapter uploads the host's Codex sign-in
(`BRUH_CODEX_AUTH` names another file) without its refresh token, so a guest
cannot sign the host out but its token expires a few days after the host last
signed in; refresh on the host before a long run. A `claude/*` model (the
`claude-subscription` provider) needs the extended binary and works the same way
with the Claude CLI's sign-in (`BRUH_CLAUDE_AUTH` names another file): the guest gets only
`claudeAiOauth` without the refresh token, never the host's file itself.
`tbench.py` keeps that sanitized copy in `bench/.cache/claude-auth/` (mode
0600) and bind-mounts the directory read-only into the agent's container; the
adapter links the guest's Claude credentials path to it. Access tokens live
only hours, so while trials run `tbench.py` checks every minute, refreshes the
host's sign-in when it would expire within two hours, and copies every host
refresh into the mounted copy ([`harbor/claude_auth.py`](harbor/claude_auth.py)),
so trials of any length see a current token and no guest can rotate the
refresh token. A bare `harbor run` has no mount and gets an uploaded copy
that expires with its token. A Claude Code arm with `kwargs.subscription =
true` signs in through the same mount (`bench/harbor/claude_code.py` links
`$CLAUDE_CONFIG_DIR/.credentials.json` to it) and gets no key: `tbench.py`
refuses such an arm with `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN` or
`CLAUDE_CODE_OAUTH_TOKEN` in its env.

`BRUH_BUILD_REV=<commit> ./bench/build.sh` builds a commit exported clean rather
than the working tree: an old commit as a baseline, or HEAD while the checkout
has uncommitted work that a benchmark binary should not carry. Revision exports
and working trees use separate Cargo target caches so a baseline build cannot
be reused for the checkout. The old shared `bench/.cache/target` directory
can be removed. A clean build of HEAD passes the staleness check, with a note that uncommitted changes are not in
it, and also writes `bench/dist/bruh-<commit>`; link that to
`bench/dist/bruh-baseline` to run it as the `bruh-script-pinned` arm. The
`bruh-lean-env` arm runs bruh in a container with only ripgrep and python3.
`resume <run>` finishes an interrupted run: Harbor keeps finished trials and
runs only the rest. For runs using the default binary, including the compactor
suites, keep the original `bench/dist/bruh` throughout the run. The runner
checks the recorded digest before each Harbor job, including on resume, but
cannot detect a replacement inside an active job. Restore the original build
if the check fails. If Harbor's `.env.local` defines `BRUH_BINARY` and the
shell leaves it unset, runs with a recorded digest refuse to launch: earlier
trials may have used the dotenv binary instead. Verify the prior build before
resuming with an explicit shell override that matches the recorded digest;
otherwise start a fresh run with an explicit override. Runs started with a
nonempty shell `BRUH_BINARY` remain exempt from
default-build checks, even if an arm opts back into the default with an empty
arm-local value. The Claude-subscription arms using the default binary
require a build with `BRUH_BUILD_EXTRAS`.

**Fix the general problem, never the task.** A failing task is a symptom; the
change it leads to must make sense for a user who never heard of the task.
Before committing one, check:

- Its text (prompt, tool description, error message) names nothing from the task:
  not its files, its tools, its data, its phrasing. An example taken from the
  task teaches the model the benchmark, not the lesson.
- It is something another harness, or a careful engineer, would also want: the
  same behaviour in Claude Code or Codex is good evidence, a special case for
  one command is bad.
- It is measured on tasks other than the one that found it: the full sweep
  (`grind`), or a handful of tasks of the same kind that played no part in
  finding it, not just a re-run of the original task.

The task that found a problem can confirm the fix works; only tasks that did not
find it can show it generalises.

Read the numbers the way they deserve. Sixteen tasks means one task is six points
of solve rate, and agents are not deterministic: a difference whose interval
spans zero is not a result, and a three-point gap never is. Tokens, cost, time
and steps are much lower-variance and are where a harness change usually shows
first; the tool error rate (and `script>edit` failures in particular) is the
sharpest single signal of harness quality. For a decision, run `-k 3` or more,
and confirm on `full`.

### Known distortions

Read these before quoting a number at anyone.

- **One API key.** Every trial is billed to it, and both arms share its rate
  limits. Four trials in flight is the default; much more and the run measures
  the rate limiter. Harbor retries what its error policy calls transient (rate
  limit, overload, a dropped stream) up to twice, from scratch.
- **Credentials go into the container**, normally as `ANTHROPIC_API_KEY` in the trial's
  environment (never in a command line), and the container then runs whatever
  the model asks it to. `run` and `resume` therefore refuse to start without
  `--allow-key-in-guest`. Use a separate key for benchmarks, with a spending
  limit, and revoke it after the run. `tbench.py` reads it from its own
  environment and nowhere else.
- **Claude Code has web tools, bruh does not.** `WebSearch` and `WebFetch` are
  on, as Claude Code ships; bruh reaches the network only through `bash`. Most
  tasks do not care. Add `disable_web_search = true` to the `claude-code` arm's
  `kwargs` to take them out.
- **Neither side has a step cap.** Both run until they stop or the task's own
  timeout ends them; a timed-out trial is still verified and usually fails.
- **bruh's container gets Claude Code's packages.** Harbor installs
  `curl bash nodejs npm procps` before Claude Code, and on Debian that npm brings
  a build toolchain: gcc, make, python3, xz, dpkg-dev. Left alone, the two agents
  worked in different machines built from one image; on `build-pmars` that was
  the whole gap (Claude Code's `apt-get source` unpacked and built at once, bruh
  spent two minutes installing a compiler and hit a timeout doing it). So by
  default (`toolchain = "claude-code"`) bruh gets the same list, plus ripgrep,
  since its search is `bash` running rg and Claude Code bundles its own. That
  erases a real bruh advantage, running in a bare container, which is not what
  these tasks measure: `toolchain = "minimal"` (ripgrep, python3) or `"none"`
  measures it. Each trial's metadata records `toolchain_present`, what was
  actually on PATH.
- **Disk.** Task images are pulled once and kept between runs (`--prune` deletes
  what a run pulled, never an image that was there before). `full` prunes by
  itself; it would not fit otherwise. Each pull has a 15-minute timeout.
  A failed pull is tried again after 15 s,
  1 min and 3 min, each failure logged with docker's error; one that still fails
  skips only its job (a `tbench resume` runs it later), not the whole run.
- **Egress control.** Harbor asks once per job whether Docker can enforce a
  task's network allowlist, by starting a container with a 30 s timeout, and
  reads a timeout as "no": on a loaded host every trial of the job then fails.
  tbench runs the same probe first, allowing 5 min and two more tries, and
  passes harbor the answer; a probe that never answers skips the job, with
  docker's error. Only a job with a task that restricts some phase's network
  (the only kind harbor asks about) is probed.
- **Left containers.** Harbor stops a trial's environment when the trial
  ends, not when its process is stopped mid-trial. tbench removes the Compose
  projects named after a run's trials (including `infra-excluded/`) when a
  run or resume starts, after each job and when it ends. On Ctrl-C (SIGINT)
  or a stopped unit (SIGTERM), tbench stops starting jobs, cancels in-flight
  Docker builds, and removes leftover trial containers and networks. If
  Harbor is still running after a 10-second grace period, tbench sends it
  SIGTERM. The run exits with 130 for SIGINT or 143 for SIGTERM; `tbench resume`
  continues it. `prepare` also cancels builds on either signal and returns the
  same exit status.

### Single trials by hand

The adapter is an ordinary Harbor agent, for when a trajectory needs looking at:

```
PYTHONPATH=. uvx --from harbor==0.27.0 harbor run \
    -d terminal-bench/terminal-bench-2-1 -i fix-git -n 1 \
    --agent bench.harbor.bruh_agent:Bruh --model anthropic/claude-sonnet-5-5 \
    --ak reasoning_effort=medium -o bench/runs/scratch
uvx --from harbor==0.27.0 harbor view bench/runs
```

`harbor view` browses trajectories. bruh's own session journal is in each
trial's `agent/bruh/session.jsonl`, its ATIF form in `agent/trajectory.json`, its
output in `agent/bruh.txt`; the adapter's numbers are in `result.json` under
`agent_result.metadata`.

The adapter's offline tests run against the real Harbor from uv's cache:

```
just bench-test   # uv run --offline --no-project --with harbor==0.27.0 python -m unittest bench.test_providers ...
```

`bench/test_hlb_verdict.py`'s tests of the board's own code skip there; they run inside the
board's pinned checkout (its docstring has the command).

## Using a custom provider

Harbor's `<vendor>/<model>` still infers the built-in provider for `anthropic`,
`openai` and `moonshot`. An arm can override this with `BRUH_PROVIDER=TYPE/NAME`
in its `env` (or via `--ae` when using Harbor directly). Trial metadata retains
that exact pair. Give the bruh arm a compatible static binary and list only the
credential variable names to pass from the invoking environment. For example,
add an arm to `bench/tbench.toml`:

```toml
[arms.custom-bruh]
agent = "bench.harbor.bruh_agent:Bruh"
env = { BRUH_PROVIDER = "custom/work" }
kwargs = { binary = "/path/to/custom-bruh", provider_env = ["CUSTOM_API_KEY"], config = "/path/to/guest-config.json" }
```

Run that arm with `--arms custom-bruh --model custom/model --allow-key-in-guest`.
The bruh binary validates the kind and settings. The optional `config` is an
explicit guest bruh config (YAML or JSON); place instance settings under
`providers.custom.work`. For a named instance not explicitly configured, the
adapter writes a declaration with empty settings. For `default`, the binary
must provide an implicit default or the explicit config must declare it.
`provider_env` replaces the built-in credential variable names; use an empty
list if no variables are needed. Do not put credential values in the arm's
`env` or `config`, which can be persisted with results. Run and resume still
require `--allow-key-in-guest`; Anthropic credentials are not required for a
custom-only arm unless explicitly selected. An arm of another harness (not bruh)
names the variables it needs with a top-level `credential_env` list, for example
`credential_env = ["DEEPSEEK_API_KEY"]` on `opencode-deepinfra`; without one it needs
`ANTHROPIC_API_KEY`.

An existing guest config is never read, merged or replaced: if one is there and
the arm needs to write its own, the trial fails rather than run on settings the
job file does not name.

[tb]: https://www.tbench.ai
[hb]: https://harborframework.com/docs

## Hugging Face Harness Leaderboard

The [Harness Leaderboard](https://huggingface.co/spaces/harness-hub/harness-leaderboard)
runs coding-agent harnesses on the same open models over Terminal-Bench 2.1 and
DeepSWE v1.1 through Harbor. Its score is the mean of the two resolve rates over
three attempts per task. Its default view, Overall, weighs that score 70% and the
cost per trial 30%, each relative to the best harness for that model and effort.
The `hlb-*` suites run bruh the same way:

- **Same tasks.** Both benchmarks are checked out at the board's commits (`hlb-tb21`,
  `hlb-deepswe` in `tbench.toml`). The board's smoke, pilot, full and Lite task lists
  are copied into `hlb_subsets.json`.
- **Same model and effort.** DeepSeek-V4.1-Flash (`deepseek/deepseek-flash`) at high
  effort, through DeepSeek's own API (`DEEPSEEK_API_KEY`). The board serves this model
  through DeepInfra and the providers it checked against it. DeepSeek's API is not on
  that list, so a run here is close to a board cell but not one.
- **Same network.** Terminal-Bench agents keep the internet. DeepSWE agents run offline
  except for the model's API, through Harbor's egress allowlist, which has the effect of
  the board's in-sandbox metering proxy.
- **Same pricing.** `hlb_score.py` prices metered tokens at the board's price for the
  model, places bruh among the board's published harnesses for that model and effort,
  and labels a run on a subset as an estimate.
- **Same verdicts.** Every trial is judged by the board's own pipeline, its code pinned
  to a release (`hlb_score.py` `BOARD_COMMIT`, run by `bench/hlb_verdict.py`): an answer
  key the model received fails the trial, the run's `invalid.json` rules apply, provider
  failures and dead starts are infra, and atif-scan at the board's version flags passes
  for review. A flagged pass is listed apart, not silently counted: the board keeps it a
  pass until a maintainer fails or clears it. `bench/hlb_verdict_check.py` re-derives
  published verdicts from the board's public trial files.

```
uv run bench/tbench.py run hlb-tb-pilot --allow-key-in-guest   # then hlb-swe-pilot; hlb-tb/hlb-swe for full
uv run bench/hlb_score.py bench/runs/<tb-run> bench/runs/<swe-run>
```

**On the board's own route.** The `hlb-di-*` suites (`hlb-di-tb`, `hlb-di-swe`, and
their `-smoke` versions) run the board's setup exactly: DeepSeek-V4.1-Flash as
DeepInfra serves it (`deepseek-ai/DeepSeek-V4.1-Flash`, the checkpoint the board ran),
`reasoning_effort` high on every call, and the model's longest reply (393,216) as the
reply limit, through bruh's DeepSeek provider with a `deepinfra` instance
(`bruh-deepinfra`). Beside it, in the same jobs, runs a calibration arm: OpenCode 2.2.6
with the settings the board gives it (`opencode-deepinfra`, `bench/harbor/opencode.py`).
OpenCode here against OpenCode on the board shows how much of a gap is the setup's.
Both arms take a DeepInfra key from `DEEPSEEK_API_KEY`:

```
DEEPSEEK_API_KEY=$(cat <deepinfra key file>) uv run bench/tbench.py run hlb-di-tb --allow-key-in-guest
uv run bench/hlb_score.py bench/runs/<tb-run> bench/runs/<swe-run> --arm bruh-deepinfra
uv run bench/hlb_score.py bench/runs/<tb-run> bench/runs/<swe-run> --arm opencode-deepinfra
```

**Leaderboard Lite.** The board runs a community harness on three setups before a full
evaluation, one attempt on each of 137 tasks (the `lite` lists in `hlb_subsets.json`).
The `hlb-lite-*` suites are two of them, on DeepInfra with the same key:
DeepSeek-V4.1-Flash low and Inkling 2 Mini max. The third, GLM-5.3-Flash low, has no
suite: DeepInfra serves it at FP4, and the board admits only FP8 providers for it.
`hlb_score.py` prices Inkling as the board's own cells are priced, which is not the
DeepInfra price Lite uses.

To A/B a change on these tasks, run both arms in one job against a pinned baseline
build (the `bruh-pinned` arm reads `bench/dist/bruh-baseline`):

```
uv run bench/tbench.py run hlb-tb-pilot --allow-key-in-guest --arms bruh-pinned,bruh -k 3 --tasks a,b,c
```

`.bruh/skills/eval/SKILL.md` is the routine for an eval end to end: picking one, the A/B,
reading failures and reporting; `.bruh/skills/hillclimb/SKILL.md` the loop of rounds on top.

Task containers need more open files than Docker's usual default of 1024: DeepSWE
tasks start MongoDB, which fails with "Too many open files", so even the reference
solution scores 0. Harbor's per-job compose overrides do not reach the separate
verifier container, so set it for the Docker daemon (`tbench.py run` warns when it is low):

```
echo '{"default-ulimits":{"nofile":{"Name":"nofile","Soft":65536,"Hard":524288}}}' | sudo tee /etc/docker/daemon.json
sudo systemctl restart docker
```

The board counts a trial that saw the task's answer (hidden tests, the reference solution,
the upstream fix) as a fail, whatever the verifier said. Check trajectories before
claiming a number.
