# bench/osworld

[OSWorld][osw] scores an agent on 369 real tasks in a real Ubuntu desktop —
GIMP, LibreOffice, Thunderbird, VS Code, Chrome, the shell — and grades each one
with a verifier the task author wrote. It is the benchmark for computer use, and
nothing about the scoring is ours.

[osw]: https://os-world.github.io

## Where the agent runs, and why it matters

OSWorld's own runners put the agent on the **host**. It receives a screenshot
over HTTP, replies with a `pyautogui` call, and the harness types that into the
guest. That measures how well a model emits `pyautogui.click(960, 540)`.

bruh is not that. It has a tool surface — window-scoped screenshots, a stated
coordinate mapping per image, refusals when the window moved under it — and the
question worth answering is whether that surface gets work done in fewer steps
than a bare screen and a coordinate. Measuring it host-side would replace the
thing under test with a coordinate emitter.

So **bruh runs in the guest**, and the harness is only a harness:

```
env.reset(task_config)   OSWorld puts the machine into the task's state
upload the binary        after reset — reset reverts the snapshot
run bruh with the task instruction, on the guest's DISPLAY=:0
env.evaluate()           the task's own verifier, untouched
```

This is also the only configuration in which the numbers mean anything next to
a published OSWorld score: the agent sees what a person would see, uses the
tools it ships with, and is graded by the same checker as everyone else.

## Running it

```sh
./setup.sh                     # preconditions, clone, venv, images
./run.py                       # the whole benchmark: 369 tasks
./run.py -n 3                  # the first three, to see it work
./run.py --tasks small         # OSWorld's own 39-task subset
./run.py --domain os,vs_code   # only these domains
./run.py --task 13584542       # one task, by a prefix of its uuid
./run.py --list                # what a selection covers, without starting a guest
```

Every run that calls a model also needs `--allow-key-in-guest` (see
[Credentials](#credentials)); `--list` and `--dry` do not.

**Choosing what to run.** `--tasks` takes a set — `all` (the default), `small`,
`infeasible`, `nogdrive` — or a path to your own `{domain: [id, ...]}` JSON.
`--domain` and `--task` narrow it, comma-separated or repeated, and a task id may
be a full uuid, a unique prefix of one, or `domain/uuid`: the ids are 36
characters and nobody types those. `-n` caps the count. `--list` prints the
selection and exits, which is the cheap way to find out what you are about to
spend.

The guest's screen is always published — every run prints the URL — so you can
watch it work, which is how you find out whether a refusal was correct.

`setup.sh` checks every cheap precondition before anything downloads, because
finding out that `/dev/kvm` is unreachable after twenty minutes of transfer is
a bad way to spend twenty minutes. It verifies that a *container* can open
`/dev/kvm` rather than that the invoking user is in the `kvm` group — the
container runs as root, so group membership is the wrong question.

### Two things that make this work on a modern host

Both cost an afternoon to find, so they are written down.

**The guest is unreachable without `ip_tables`.** The container sets up the
guest's network with legacy `iptables`, which needs the `ip_tables` kernel
module. An nftables host does not load it until something asks, so the image
falls back to qemu usermode networking and prints *"port forwarding will not
work"* — and OSWorld reports that, five minutes later, as `TimeoutError: VM
failed to become ready`, which points at the wrong thing entirely. The guest was
booting perfectly the whole time.

The fallback is not actually broken. The image builds `hostfwd` rules for every
port named in `USER_PORTS`; OSWorld simply never sets it, because its provider
hardcodes the container's environment to three variables. `run.py` adds it —
see `usermode_networking_works_too` — and the guest answers in 30 seconds with
no root at all. Note the port list excludes 8006: that is the container's own
web VNC viewer, and forwarding it to the guest makes qemu reject the entire rule
set with *"Could not set up host forwarding rule"*.

`sudo modprobe ip_tables iptable_nat` is still the faster path and `setup.sh`
mentions it, but nothing here requires it.

**`controller.run_bash_script` does not work on this image.** It answers
`Failed to execute script: name '_append_event' is not defined` — its in-guest
handler references something that is not there. The `execute` endpoint works,
so every command goes through the `shell()` helper instead.

The guest disk image is about 12G compressed — 24G unpacked — and `setup.sh` fetches it, not
OSWorld. Three measurements of the same file on the same connection:

| | throughput |
|---|---|
| OSWorld's downloader (one `requests` loop, Range header) | 60 KB/s after the first few GB |
| one fresh connection | 2 MB/s |
| six parallel ranges | 23 MB/s |

The CDN throttles per connection, and never refuses or drops anything — so
retrying cannot help, because the connection is healthy, just useless. Six
ranges at once is the difference between twenty hours and five minutes.

One trap worth knowing if you rewrite this: curl's `--retry` re-issues the *same*
range and appends the answer, so a single retry duplicates every byte already
written. The first attempt here produced an 11G "remainder" for a 6.6G gap. The
resume has to recompute the range from what is on disk.

The image lands in `docker_vm_data/`, beside the clone rather than inside it, so
that deleting `vendor/` costs a `git clone` and not another 12G.

`--dry` brings the guest up, installs bruh, proves the desktop tool can see the
guest's screen, and stops before the model is called. It is how you check a
guest image or a new backend without spending anything:

```sh
./run.py --tasks small --domain os -n 1 --dry
```

### Credentials

The guest is a throwaway machine with an agent, a browser and a shell on it,
executing instructions that came from a task file. Handing it a credential is a
decision, so this never goes looking for one in your home directory:

```sh
OPENAI_API_KEY=sk-... ./run.py --allow-key-in-guest -p openai-compat/default -m some-model
ANTHROPIC_API_KEY=sk-ant-... ./run.py --allow-key-in-guest -p anthropic/default -m claude-opus-5
```

A real run refuses to start without `--allow-key-in-guest`. The key is uploaded
to the guest as a file the launch sources and deletes, never written into a
command line, but the agent and anything it runs in the guest can read it. Use a
separate, spend-limited key for benchmarks and revoke it after the run.

`--provider` takes `type/name` (default: `openai-compat/default`); named instances
such as `openai-compat/work` are accepted too. The API key variable passed into
the guest follows the provider type, while results retain both the type and instance name.
For a non-default bruh instance, if the guest has no `~/.bruh/config.yaml`, the
runner creates one with empty settings for that name, using the explicit
credential rather than host instance settings. Default selections without
explicit settings and Claude Code do not touch that config.

Existing guest configs are never read back or modified. They must already
declare the chosen `type/name` pair; otherwise bruh fails its registry lookup
rather than falling back to another instance. Existing instance settings,
including credential paths, remain authoritative.

To use a custom provider, pass a guest-compatible `--binary PATH`,
`--provider TYPE/NAME`, and repeat `--provider-env NAME` for the variables to
copy from the invoking environment, replacing the default names. If the custom
kind needs a declaration or nonempty settings, pass `--provider-settings FILE.json`:
this is just the instance's settings, not a full bruh config. The runner uploads
these as a separate file and refuses to replace an existing config. The binary
validates the kind and settings. The guest never gets the host config or login
files automatically. Keep credentials out of the settings file; pass only
disposable credentials, and use `--allow-key-in-guest` for every live run.

Use a scoped key. It is the only thing on that machine worth stealing.

Kimi Code keys are not accepted here: they come with a programming membership
and are meant for coding tools, while OSWorld is general desktop automation.
Use a general-purpose API key from the model provider.

## What the guest is

Measured, not assumed — from a running one:

```
Ubuntu 22.04.3 LTS   glibc 2.35   user `user`   HOME=/home/user   DISPLAY=:0
present: xrandr, wmctrl, python3      missing: xdotool, ImageMagick, scrot
window manager: mutter
```

The X11 backend shells out to `xdotool` for input and window geometry and
ImageMagick's `import` for pixels, and the image carries neither — it is built
for `pyautogui`, which talks to Xlib directly. The runner installs them (8s and
12s respectively, from the image's own apt lists, no `apt-get update` needed)
and **says that it did**, in `missing_tools`. A run where the guest had to be
modified should not be quietly compared against one where it did not.

It reinstalls them every task, because it has to: the docker provider's
"revert to snapshot" destroys the container, so each task starts from the
read-only disk image again. Same for the binary — hence "after reset" in the
sequence above, which is the one ordering mistake that costs an hour to find.

The desktop tool has been verified **inside this guest**, not merely against it.
`crates/desktop/tests/x11.sh`'s test binary, built for the guest's glibc and run
on its display:

```
display :0 — Virtual-1 1920x1080
xev received the click at screen (290, 292) — the mapping said (290, 292)
dragged from (190, 242) to (390, 342) with 13 motion events
xev received exactly the two characters, in order: ["h", "i"]
```

Firefox is the browser bruh drives directly; OSWorld's `chrome` domain is
Chrome. Those tasks therefore go through the desktop tool — clicking in a
browser like a person — which is precisely what OSWorld set out to measure, so
they are left in rather than filtered out.

## Comparing against Claude Code

```sh
export ANTHROPIC_API_KEY=sk-ant-...
./run.py --allow-key-in-guest -a bruh -p anthropic/default -m claude-opus-5 --tasks small
./run.py --allow-key-in-guest -a claude -m claude-opus-5 --tasks small
```

Same model, same guest image, same task configs, same evaluators, same prompt —
including OSWorld's password preamble — and the same API key, because Claude
Code reads `ANTHROPIC_API_KEY` exactly as bruh's `anthropic` provider does. **Hold the model fixed or the number is
about model choice wearing a benchmark as a disguise.**

Claude Code installs as a standalone 205MB ELF needing nothing newer than
`GLIBC_2.26`, which the guest's 2.35 satisfies. No node in the guest, no `npm
install` per task: it uploads in about two seconds, because uploads into the
guest run at roughly 100MB/s (measured: 96MB in 0.94s). `DISABLE_AUTOUPDATER=1`,
since a harness that updates itself mid-sweep is not the harness the sweep
measured. Both agents run in `/home/user` so neither gets a different view of
the machine.

### Why bruh runs with `--no-browser` here

Its browser tool drives its **own** private Firefox. OSWorld's browser tasks are
set up in the guest's Chrome, and a separate Firefox cannot see that state — so
offering the tool costs a round trip to discover it is the wrong door. Measured
on `chrome/a96b564e`:

```
● browser {"action": "screenshot"}
● browser {"action": "navigate", "url": "https://discussions.flightaware.com"}
● bash pgrep -af firefox
● desktop {"action": "windows"}
● ... twelve desktop calls, task passed
```

The task was won by the desktop tool either way; the browser calls were a false
start. Turning it off is a misconfiguration removed, not a handicap: the window
holding the task is on screen, and `desktop` is how you reach it. The browser
tool has its own benchmark in [`../browser`](../browser/README.md), where it is
measured against Playwright MCP on pages that are actually Firefox's to drive.

### Why Claude Code gets no computer-use tool here

The browser benchmark could compare bruh's browser tool against **Playwright
MCP**, because that is the reference browser-automation server with about 5.9M
weekly downloads — a serious opponent whose losses mean something.

There is no equivalent for the desktop. Claude Code ships no computer-use tool,
and the computer-use MCP servers on npm have between 19 and 1,289 weekly
downloads. Wiring one in and reporting the result would produce a flattering
number about a stranger's side project, not a measurement. So the `claude`
column is **Claude Code as delivered**: shell and file tools, no desktop.

That makes the comparison a comparison of *products*, which is the honest thing
it can be and also what a user actually chooses between. The `tools` column per
task shows exactly which tasks needed a desktop at all — and `--only desktop` on
the bruh side isolates the tool surface separately. `--claude-mcp` exists for
anyone who disagrees and has a server they trust.

## The number measures bruh, which is not only the desktop tool

### The 39-task subset

`test_small.json`, `claude-opus-5` on both sides, OSWorld's own evaluators, same
guest image, same prompt, same credential. Restricted to the 34 tasks both
harnesses actually scored, because denominators drift — a task whose *setup*
fails for one run and not the other would otherwise compare two different
benchmarks:

| | bruh | Claude Code |
|---|---|---|
| score | **26/34 (76%)** | 17/34 (50%) |
| agent time | 90m | 62m |
| tool calls | 776 | 379 |
| cost | — | $15.59 |

Per domain, bruh wins or ties every one:

| domain | bruh | Claude Code |
|---|---|---|
| chrome | **4/4** | 2/4 |
| gimp | **2/2** | 0/2 |
| libreoffice_calc | 3/3 | 3/3 |
| libreoffice_impress | **2/2** | 1/2 |
| libreoffice_writer | 2/2 | 2/2 |
| multi_apps | **7/13** | 4/12 |
| os | 1/2 | 1/2 |
| thunderbird | 2/2 | 2/2 |
| vlc | 0/2 | 0/2 |
| vs_code | **3/3** | 2/3 |

Nine tasks separate them and bruh takes all nine; there is none the other way.
The call counts say more than the scores do — Claude Code loses in 2 to 16
calls, bruh wins in 5 to 38. It is not being outfought, it is running out of
moves: no way to touch a window, so it stops early. `vlc` beats both.

**What this number is not.** 76% is far above published OSWorld results, and that
is not a triumph — bruh has a shell and the leaderboard agents have a screen and
nothing else. It is a comparison of two products a person might install, on tasks
set in a desktop, with the model held fixed. It is not a leaderboard entry, and
`--only desktop` is the column that would be.

Four of the 39 could not be set up: three need Google Drive OAuth against a real
Google account (hence OSWorld's own `nogdrive` set) and one dropped the guest's
connection during setup, identically for both agents. They are excluded rather
than counted as losses, because a task whose setup failed is not a task an agent
got wrong — counting them would take eight points off everybody and say nothing
about anyone.

### Three tasks, three configurations

The smaller probe that came first, kept because it is the only place the
`--only desktop` column was measured. Three tasks, `claude-opus-5` throughout,
all through the same harness code:

| task | bruh | Claude Code | bruh `--only desktop` |
|---|---|---|---|
| os — recover a file from Trash | **1.0** 15s, 4 calls | **1.0** 25s, 5 calls, $0.16 | **1.0** 91s, 15 calls |
| os — create a confined SSH user | 0.0 70s, 9 calls | 0.0 226s, 18 calls, $0.80 | 0.0 256s, 37 calls |
| vs_code — replace text in a document | **1.0** 30s, 5 calls | **1.0** 25s, 4 calls, $0.13 | **1.0** 55s, 13 calls |
| | **2/3** · 116s · 18 calls | **2/3** · 277s · 27 calls · $1.08 | **2/3** · 402s · 65 calls |

Tool mix, which is the whole story:

| | bruh | Claude Code |
|---|---|---|
| os — Trash | `bash` x3, `desktop` | `Bash` x5 |
| os — SSH user | `bash` x9 | `Bash` x18 |
| vs_code — replace text | `desktop` x3, `bash` x2 | `Bash` x4 |

Same score. bruh took 42% of the wall clock and two thirds of the tool calls.
Claude Code solved all three entirely through the shell — it has no other way to
touch a desktop — and on the one task where a GUI was the natural route
(`vs_code`, editing an open document) it went around through the filesystem
instead and was right to, because that is the tool it has.

So the honest reading of the middle column: **on OSWorld tasks that a shell can
reach, the two harnesses are equally capable and bruh is quicker.** Nothing here
says bruh's desktop tool beats Claude Code's desktop tool, because Claude Code
does not have one.

The third column is what says something about the tool surface. Given *only* the
desktop tool, bruh gets the same 2/3 by clicking — at four times the calls and
three and a half times the wall clock of its own default configuration. That is
the honest cost of a GUI when a shell would do, and the reason the default
configuration keeps both.

### A failure worth reading rather than fixing

The SSH task is instructive. bruh created the user, built an SFTP chroot jail,
verified the login was confined, and removed its own test file. The evaluator
wants `getent passwd charles` to report `/home/test1` as the home directory and
an interactive SSH login to succeed; bruh set the home to `/files` inside the
jail and forced `internal-sftp`, which is a defensible — arguably stricter —
reading of "only allowed to access the folder /home/test1".

That is a real 0.0 and it stays a real 0.0. OSWorld's evaluators encode one
solution's shape, every agent on the leaderboard is scored against the same
shape, and a harness that negotiated with the checker on its agent's behalf
would be worthless. Read the trajectory, then leave it alone.

**Claude Code failed it identically.** Same chroot jail, same root-owned
`/home/test1`, same writable subdirectory, same `ForceCommand internal-sftp`, and
the same unprompted explanation that an interactive confined shell would be
weaker. Two harnesses, same model, converging on the same defensible answer and
both scoring zero, is good evidence that the binding constraint on this task is
the evaluator's expected shape and not either harness. It is also a reminder
that with the model held fixed, a shared failure says something about the model
and nothing about the tooling.

## What is recorded

One JSON file per task in `runs/<timestamp>/`, and a `results.json` for the
sweep. Each row carries the score, the seconds, and the **trajectory read from
bruh's own session file** rather than scraped from its terminal output:

```json
{
  "domain": "os",
  "score": 1.0,
  "seconds": 71.4,
  "calls": 6,
  "tools": { "desktop": 4, "bash": 2 },
  "items": 19
}
```

`tools` is the interesting column. A task done in four `desktop` calls and two
`bash` calls is a different result from the same score in thirty screenshots,
and the difference is the thing this whole tool surface is a bet on.

`timed_out` appears when the agent was still going at `--timeout`. The agent runs
in the background in the guest and is polled, rather than inside one HTTP
request, because the guest's `execute` endpoint gives up at 120 seconds and
returns an **empty string** — not an error, not a partial answer. A task needing
longer looked like an agent that had done nothing, while its own session file
recorded nineteen completed tool calls. That is how the SSH task above went from
"120.0s, no output" to "191s, 29 calls, and here is exactly what it did".
