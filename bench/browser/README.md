# bench/browser

Scoring bruh on driving a browser. Ten tasks, a programmatic verdict each, no
network.

```
cargo build
./bench/browser/run.py                        # all ten
./bench/browser/run.py -n dialog new-tab      # just these
./bench/browser/run.py --headful              # watch it work
OPENAI_API_KEY=... ./bench/browser/run.py -p openai-compat/default -m gpt-5.6-sol
```

`--provider` takes an explicit `type/name` pair, including named instances such
as `openai-compat/work`. Without it, bruh uses `openai-compat/default`, or
`anthropic/default` when `--model` starts with `claude`. Each reads its API key
from the environment (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`).

For a statically linked custom provider, use `--bruh PATH --provider TYPE/NAME`
with repeated `--provider-env NAME` flags and/or `--provider-settings FILE.json`.
The env flags replace the default credential variable names; values come from the
invoking environment. The JSON is only the selected instance's settings, not a
bruh config: the runner writes it in the temporary home and the binary validates
it. Keep secrets in the explicitly passed environment, not settings files. An
instance named `default` without settings depends on the binary supplying an
implicit default for that kind; use a settings file (`{}` if sufficient) to
declare it explicitly.

## Where it stands

18/18 on 2026-08-28, `gpt-5.6-sol`, 382s and 66 browser
actions for the set — 2 to 7 actions per task, **0 refused**.

Refs are worth the number they moved: the sixteen tasks that predate them went
from **73 actions to 61** on the same model, because a click no longer costs a
`getBoundingClientRect` round trip and a `<select>` no longer costs three.
`login` went 7 → 5, `scroll-find` 7 → 5, `select-option` 4 → 3.

`refused` counts calls the tool rejected: a missing argument, a bad combination,
an unknown action. It is reported per task because it answers a design question
that is otherwise argued rather than measured — whether the tool's flat schema
needs to express which arguments go with which action. At zero, it does not. Recorded as a data point rather than a claim: rerun it, the
number is the number.

A run that scores lower is worth reading before blaming the model. Two of these
tasks were written *because* the tool failed them, and the first full run found a
bug in it.

## Against Claude Code

`-a claude` scores **Claude Code + Playwright MCP** on the same tasks, with the
same scoring, so the harnesses can be compared instead of argued about. It gets
its own MCP config (`--strict-mcp-config`, Playwright MCP pinned to 0.0.86,
`--isolated --headless`), because inheriting whatever is in someone's global
config would make the number depend on their setup. Both agents run with a
temporary HOME and only the selected provider's credential environment
(`ANTHROPIC_API_KEY` and optional `ANTHROPIC_BASE_URL` for Claude Code), never
the operator's CLI logins.
Kimi Code keys are refused: they come with a programming membership meant for
coding tools, and these are general browser tasks.

Same model, same 18 tasks, `claude-opus-5`:

| | passed | wall clock | browser actions | **tool calls** |
|---|---|---|---|---|
| bruh + its `browser` tool (Firefox/BiDi) | 18/18 | 383s | 68 | **73** |
| Claude Code + Playwright MCP (Chromium) | 18/18 | 612s | 89 | **137** |

**Tool calls is the column that matters**, and an earlier version of this table
did not have it. Counting only *browser* calls flatters a harness that shells
out: Playwright MCP hands its snapshot back as a file path, so the agent `cat`s
it, and it `curl`s page sources too. Those are model round trips exactly like a
click is. With them counted, 137 against 73 explains the 612s against 383s.

### Two corrections to how this was measured

The first published version of this table was wrong twice, in opposite
directions, and both are worth writing down.

**"It is MCP startup" was a guess, and it was false.** Measured: Claude Code
with no MCP does a trivial turn in 3.9s, with Playwright MCP in 5.6s — the
server costs 1.7s, not the 20s claimed. Its own telemetry for one `click-button`
run: 26.6s total, **25.8s of it inside the API**, 7 turns, ~150k cached input
tokens per turn. It is turns and context, not process startup.

**The working directory was a confound this benchmark introduced.** Claude Code
reads `AGENTS.md` and `CLAUDE.md` from its cwd, and the runner was starting it in
this repository — so it loaded bruh's own documentation into its context while
doing a browser task, and wrote Playwright's snapshot files into the working
tree. Both agents now run in the same throwaway directory as the browser
profile.

Neither error was deliberate; one flattered Claude Code and one penalised it.
The lesson is the boring one: a harness comparison measures the harness *and the
conditions*, and the conditions have to be in the table.

**The action count is the interesting column, and we lost it.** Playwright MCP
took 71 to our 80, and the gap is concentrated:

- `login`: **3 actions to our 7.** `browser_fill_form` fills every field of a
  form in one call. Ours did one field per call, which is one model round trip
  per field, which is the whole cost.
- `scroll-find`: **2 to our 4.** Their snapshot names off-screen elements, and
  clicking one scrolls it into view. Ours defaulted to what is on screen, so the
  model scrolled first and read again.

Both are now closed, to the action — and both held up under the corrected
measurement:

| task | bruh before | bruh after | Claude Code + PW MCP |
|---|---|---|---|
| `login` | 7 | **3** | 7 calls |
| `scroll-find` | 4 | **2** | 6 calls |

The flawed table is what pointed at these two, and they were real. A measurement
being imperfect does not make what it found untrue — it just means the headline
number was not the finding.

`form_fill` takes a whole form in one call; `read_page` covers the page rather
than the viewport. The set went from 80 browser actions to 68, and 73 tool calls
against 137 — arrived at by measurement rather than argument, which is what a
comparison is for.

Fair to the other side: the shell round trips are a property of Playwright MCP's
file-based snapshot output, not of Claude Code deciding to shell out for fun.
This measures the combination, because that is what someone actually runs.

## The rule

Same as [the other bench](../README.md): **hold the model fixed, or the number
means nothing.** With one model, a difference between runs is the tool surface,
the description the model reads, the screenshot's fidelity and the error
recovery — the harness. With two models it is a comparison of model choice
wearing a benchmark as a disguise.

## How a task is scored

The page decides, not the agent. Each one calls `done('ok')` when its own
success condition is met — the right button, the right text in the right field,
the right pair of choices — and `done('wrong:…')` when a plausible wrong thing
happens instead. `done` fetches `/done`, which this script is serving, so:

- an agent that says it finished without finishing scores zero;
- a wrong-but-confident click is distinguishable from never getting there, which
  is the difference between a model problem and a tool problem;
- the verdict survives the browser being killed, because it was recorded
  outside it.

Each run gets a fresh Firefox profile and its own bruh process. Nothing carries
between tasks.

## The tasks

Deliberately in the shape MiniWoB++ uses — one page, one goal, a machine-checked
outcome — and deliberately chosen so that each one fails for a *different*
reason when something is wrong.

| task | what it takes |
|---|---|
| `click-button` | click one of four plausible buttons, and not the destructive one |
| `enter-text` | click a field, type an exact string, submit |
| `click-checkboxes` | set two boxes and leave two alone — a wrong click is visible in the verdict |
| `login` | three fields including a checkbox, in one pass |
| `scroll-find` | the target is 1400px below the fold |
| `dialog` | a `confirm()` that blocks the browser until something answers it |
| `new-tab` | the answer is in a tab a link opens; requires noticing, switching, reading |
| `search-select` | type to filter a list, then click a result that did not exist before typing |
| `read-number` | count red squares in a grid — answerable from the screenshot only |
| `two-step` | a wizard where step 2 only exists after a correct step 1 |
| `select-option` | a native `<select>`, whose option list is drawn where no click can reach it |
| `iframe` | the control is inside a frame, so `text` cannot see it and only coordinates work |
| `drag-slider` | a range input — press, travel, release, or nothing moves |
| `hover-menu` | the item does not exist until the pointer is over its parent |
| `late-content` | the button appears three seconds late; patience or nothing |
| `scroll-container` | the page does not scroll, a box inside it does, so the wheel has to be over the box |
| `overlay` | a nearly invisible full-page veil over the target — the click has to be diagnosed, not repeated |
| `dense-grid` | 165 visually identical buttons; only the accessible name says which is which |

`dialog` and `new-tab` are there because both were silent failures until they
were not: an `alert()` used to wedge the session until the command timed out, and
a tab opening used to be invisible.

`overlay` and `dense-grid` came with refs, and are the two tasks coordinates
cannot do honestly: one needs the click that failed to say *why*, the other needs
an element named rather than measured. `dense-grid` takes two calls — read the
page, click the ref.

The second six exist because the first ten stopped discriminating. A benchmark
everything passes measures nothing, so each of these targets a specific way a
coordinate-driven browser tool can be useless: a widget drawn outside the page,
content the DOM text cannot see, a gesture rather than a click, an element that
only exists while hovered, a page that is not finished, and a scroll that has to
land somewhere specific.

## Why not WebArena or WebVoyager

Those are the public numbers, and they measure something else.

- **[WebArena][wa]** / **VisualWebArena** — self-hosted clones of a shop, a
  forum, a GitLab and a wiki, with 800+ tasks and functional evaluation. The
  right benchmark for *agent* quality, and it needs a stack of Docker images and
  hours per run.
- **[WebVoyager][wv]** — 643 tasks on fifteen live sites, judged by a model.
  Realistic, and not reproducible: the sites change under you, and the score
  moves with them.
- **[Mind2Web][m2w]** — offline traces. Measures action prediction, not a
  browser being driven.
- **[MiniWoB++][mw]** / **[BrowserGym][bg]** — small synthetic pages with
  rewards. Closest to this, and the model here.

This directory is for the layer under all of them: whether the *tool* is honest.
Whether a click lands where the screenshot said it would, whether a dialog stops
the session, whether a tab that opens is reported. A bad number here is a bug in
`crates/browser`; a bad number on WebArena is usually the model. Running both is
the point — this one first, because it is cheap and it fails for reasons that can
be fixed.

[wa]: https://webarena.dev
[wv]: https://github.com/MinorJerry/WebVoyager
[m2w]: https://osu-nlp-group.github.io/Mind2Web/
[mw]: https://miniwob.farama.org
[bg]: https://github.com/ServiceNow/BrowserGym
