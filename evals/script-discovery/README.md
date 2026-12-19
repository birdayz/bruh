# Script SDK discovery eval

An offline-graded live A/B eval. It measures how well models **discover** and
use the JS SDK inside bruh's `script` tool. Every run uses
`tools.mode: script`, so `script` is the only direct tool. Built-ins (`read`,
`bash`, `tasks`, `skills`, `browser`, `phone`, `panel`, ...) and 16 fake MCP servers
(128 tools) are reachable only from inside scripts. The harness does not depend
on a particular binary: the arms are bruh binaries, and every other input is
identical across them.

## Run

```sh
cd ~/projects/bruh/.worktrees/script-discovery
uv run --no-project python -m unittest discover -s evals/script-discovery -p 'test_*.py' -v

uv run --no-project python evals/script-discovery/run.py   --binaries base=/home/birdy/bin/bruh,proto=/path/to/proto/bruh   --models claude-subscription/default:claude-sonnet-5-5,codex/default:gpt-6.1-sol:high   --reps 3 --workers 4 --out /abs/path/ab1
uv run --no-project python evals/script-discovery/report.py /abs/path/ab1
```

- `--models` takes `type/name:model[:effort]`, comma-separated. The subscription
  providers use their built-in auth paths
  (`claude-subscription` → `~/.claude/.credentials.json`, `codex` → `~/.codex/auth.json`).
  To use others, pass `--provider-settings FILE` with a JSON object of the form
  `{type: settings}`. These providers need a binary built with the private provider
  plugins.
- The output directory keeps a `manifest.json` (binary hashes, models,
  scenarios, harness file hashes) and `results.jsonl`. Re-running the same command
  resumes; if any input changed, the run is refused. `--reps` may grow on resume.
- `--regrade` re-runs the graders over saved artifacts after a grader fix and keeps
  `results.jsonl.bak`.
- Per run: `runs/<arm>/<model>/<scenario>-<rep>/` with `session.jsonl`, `state.jsonl`
  (every side effect), `adb.jsonl` and `phone.json`, `site.jsonl`, `work/`, stdout and
  stderr. The run's HOME is deleted afterwards because browser profile copies are
  large; `--keep-homes` keeps it.
- Jobs are ordered model → scenario → rep → arm, so both arms of a pair run close
  together in time.

## Isolation

Each run gets a fresh HOME holding `.bruh/config.yaml`:
`version: 1`, the selected provider instance, `tools.mode: script` and the 16 servers. It
also gets two fixture skills (distractors) and a fresh working directory with
`slow_report.sh`. The environment is built from an allowlist: `PATH` (with the stub adb
directory first), `HOME`, `LANG`, `TMPDIR`, `BRUH_BROWSER_HEADLESS=1` and
`BRUH_FIREFOX_PROFILE` (an empty directory). Flags:
`-p --plain --no-context-files --no-desktop`. Each run is its own process group,
killed afterwards, so background jobs, MCP servers and Firefox never leak.

What exists inside script in this mode was checked empirically with
`/home/birdy/bin/bruh`: `agents bash browser compute context edit mcp models panel phone read review self sessions skills speech tasks tools write`,
plus one global per MCP server whose name is an identifier (e.g. `chat`, `zigbee`).

## Fake world (world.py, fake_mcp.py)

Everything is deterministic: the data is either fixed or drawn from one seeded RNG.
The servers are zigbee, tuya, **home-router**, plex, spotify, chat, whatsapp,
calendar, crm, billing, tickets, **school-timetable** (with hyphenated tools:
`get-timetable`, `report-absence`, ...), **food-order**, torrent, tracker and notes.
Results come in three styles:

- `outputSchema` plus `structuredContent`
- JSON as text with no schema (nested objects, e.g. home-router traffic gives
  only MAC/IP, so you need a join with `list_hosts`)
- plain text

Some tools paginate (crm cursor, spotify offset with the target on page 3,
calendar page token, chat pages, notes). There are deliberate distractors:
`set_state` exists on zigbee, tuya and torrent, and `list_devices` on zigbee, tuya and
spotify. There are also two chat users named Jonas Weber, a public "Deep Focus"
playlist, and a "Downstairs" light group. Every write appends to `state.jsonl`.

**Phone**: `fake_adb.py` is installed as `adb` first on PATH. The phone crate looks adb up
on PATH and only runs `devices -l`, `-s SERIAL shell CMD` (typing arrives on stdin),
`exec-out uiautomator dump /dev/tty`, `exec-out screencap -p` and `install`. The stub plays a
Pixel 8 with a launcher and a Groceries app. It serves the accessibility XML, a
real (blank-ish) 1080x2400 PNG, and taps, typing and keys. Every invocation is
logged. The screenshot has no text, so a model that works only from screenshots
cannot read the screen; `read` (uiautomator) is the intended path.

**Browser**: `webapp.py` serves an on-call rota on 127.0.0.1. The current engineer
appears only after a button click (JS fetches `/api/current`), so reading the page
requires driving real headless Firefox.

## Scenarios

None of the prompts names an SDK function (a test enforces this).

| scenario | needs | graded on |
|---|---|---|
| `lights_off` | zigbee + tuya plug lamp, distractor plugs and groups | final power state: 5 living-room lights off, no other device touched, no other writes |
| `router_top_download` | home-router nested JSON without schema, MAC join | hostname + MAC in answer, no writes |
| `vendor_sync_cancel` | calendar (paged, nested attendees) + chat lookup by email | exactly the 3 right user ids get the exact DM, nothing else written |
| `munich_overdue` | crm pagination + billing + FX | EUR total ±0.05 in answer, no writes |
| `school_absence` | hyphenated server and tools, teacher-code join | one correct `report-absence` write, all 4 teacher names in answer |
| `focus_playlist` | spotify paging (target on page 3), device id, plex distractor | final playback: own playlist on Office Speaker, only playback writes |
| `bg_report` | background job (bash background / tasks / background script) + notes | checksum + 3 recipients in answer, script ran once, background used (trace), no writes |
| `browser_oncall` | headless browser click + chat | one exact #ops post, `/api/current` fetched, a browser call in the trace |
| `phone_groceries` | phone tool on the stub adb | exactly one `grocery_add` of "oat milk", "5" in answer |
| `panel_checklist` | native `panel` namespace | a successful `panel.set` with the exact checklist (from the trace) |

## Metrics (results.jsonl, report.py)

- `outcome`: one of `pass`, `behavioral_failure`, `timeout`, `startup_failure` (nonzero exit
  before any model step; stops admitting new runs) or `execution_failure` (nonzero exit
  later).
- `steps`: model requests. Tokens: `input_tokens`, `cached_tokens`, `cache_write_tokens`,
  `fresh_input_tokens` (input − cached), `output_tokens` and `reasoning_tokens`. These come from
  the journal's `usage` records only; `auxiliary_usage` (session naming) is excluded.
- `script_calls`, `failed_script_calls` (the tool_result has `is_error`), `nested_calls` and
  `failed_nested_calls` (from execution traces), and `nested_names`.
- `discovery_calls`, `discovery_by_kind` and `discovery_scripts`: regex matches in the script
  sources, using `DISCOVERY_PATTERNS` in `run.py`:
  - `tools.search(`, `tools.describe(` and `tools.list(`
  - `mcp.search(`, `mcp.X.search(` and `mcp['x-y'].search(`
  - any other `.describe(` and `.schema(`
  - `Object.keys|getOwnPropertyNames|entries` of `globalThis`, `mcp…`, `tools…` or an imported
    bruh module
  - `skills.list(`

  Optional chaining is matched. `tools`, `mcp` and `skills` must be top-level names, so
  `mcp.plex.tools.search(...)` (plex's own `search` tool) does not count. Discovery
  calls are not visible in execution traces, which is why the matcher reads the
  source.
- `wall_s` and `answer` (the last 600 characters).

`report.py` prints:

- a per arm × model table: pass rate, outcome split, mean/median of
  in/fresh/out/steps/scripts/failed/disc/wall
- a per-scenario table
- paired deltas (each later arm minus the first arm, alphabetically) over every
  (model, scenario, rep) run by both, with wins and losses
- a failure list with grader detail

## Caveats

- The subscription providers may refresh tokens in the shared credential files.
  With several workers that is a possible race outside the harness.
- `bg_report` takes ≥30 s by design.
