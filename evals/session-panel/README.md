# Session panel eval

Does an agent find and use the session panel (`panel.*` in script,
`docs/specs/panel.md`), and does what it publishes fit the column? Each task
runs `bruh -p` in a fresh workspace with the caller's own config (provider,
model, tool mode) and real model calls, and is graded from the session's
journal (the nested calls its scripts made) and its `panel.json`.

Tasks (`run.py`): `explicit` (show results in the side panel), `progress`
("keep me posted", no mention of the panel), `subagents` (two children each
keep a section), `decoy` (a skill named `grafana-panels` competes for
"panel"), `widget` (a compact status grid of 12 services), `layout` (a release
plan with long steps). Layout is measured, not judged: title and note lengths,
table columns, and lines that would run past two lines of about 43 characters.

A one-shot run has no web frontend, so it lacks the system prompt sections a
web conversation adds. `--web-prompt FILE` gives them as project instructions
(an `AGENTS.md` in the workspace) instead.

```sh
cat crates/web/src/{chart,widget,panel}_prompt.md > /tmp/web-prompt.md
cd evals/session-panel
uv run --no-project python run.py --variant new=$HOME/bin/bruh --web-prompt /tmp/web-prompt.md --reps 3 --out /tmp/panel-eval
uv run --no-project python report.py /tmp/panel-eval
```

## Results (2026-12-17, claude-opus-5-5, `tools.mode: script`, 3 runs each)

| task | before the panel was described (`2016e195`) | namespace in the script description | plus "keep the user posted" | plus the web prompt's panel section |
|---|---|---|---|---|
| explicit, decoy, subagents, layout, widget | 15/15 | 15/15 | 15/15 | 15/15 |
| progress ("keep me posted") | 0/3 | 0/3 | 0/3 | 3/3 |

- Named in the prompt, the panel is always found, even before `panel` was in
  the script tool's description (the model asks `tools.describe`). The decoy
  skill was never loaded.
- Without the panel section in the system prompt, "keep me posted" means chat
  messages, whatever the tool description says. With it, every run published a
  checklist first and patched it after each file.
- No validation errors in any run. Longest title 19 characters, longest note
  33, tables at most 2 columns. No run built a widget: a 12-service grid came
  out as `stats`.
