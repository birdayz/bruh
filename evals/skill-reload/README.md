# Skill reload eval

Does a model load a skill again that the chat already holds? A loaded skill's
instructions stay in the conversation until it is unloaded (see
[plugins § Skills reference plugin](../../docs/specs/plugins.md#skills-reference-plugin)),
so a second load of the same revision changes no context: it costs a tool call
(often after a `skills.list()`), a journal record holding the whole snapshot,
and a card in the transcript.

Each run is one multi-turn chat (`bruh -p`, then `--resume` per turn) in a
fresh HOME with `tools.mode: script`, a small Python repository and three
skills: `sam-voice`, a personal-voice skill whose description is deliberately
broad (it also claims PR, RFC and review critique), and two distractors.
Graded from the journal: the skills each user turn loaded.

Scenarios:

- `warm`: turn 1 asks for the voice skill by name; turns 2 to 5 are repository
  work (review a diff, fix a test, reply to a reviewer, a second review pass).
- `cold`: the same work without turn 1. Measures loads the work alone attracts.
- `strong`: `warm` plus two turns that match the description head-on ("how would
  I respond", "critique this RFC the way I would").
- `refresh`: `warm`'s first two turns, then the skill file is edited and the
  user asks to reload it. Here a second load is right: the eval checks that
  the wording against reloads does not block one the user asks for.

```sh
uv run --no-project python evals/skill-reload/run.py \
  --arm base=$HOME/bin/bruh --arm new=/path/to/new/bruh \
  --model codex/default:gpt-6.3-astra --reps 3 --out /abs/path/out
uv run --no-project python evals/skill-reload/run.py report /abs/path/out/results.jsonl
```

A reload is a load of a skill an earlier call in the same chat already loaded.

## Results (2026-12-28, `tools.mode: script`)

`base` is main at `a36e37e6`. `new` says in four places that a loaded skill
stays loaded until it is unloaded and is not loaded again unless the user asks
for a reload: the retained context header, the load result, the catalog
description and the system prompt.

| model | scenario | base: chats | with a reload (reloads) | new: chats | with a reload |
|---|---|---|---|---|---|
| claude-sonnet-5-6 | warm | 4 | 0 | 3 | 0 |
| claude-sonnet-5-6 | cold | 4 | 0 (no loads at all) | 3 | 0 (no loads at all) |
| claude-sonnet-5-6 | strong | 4 | 0 | 3 | 0 |
| gpt-6.3-astra | warm | 9 | 3 (6) | 6 | 0 |
| gpt-6.3-astra | strong | 3 | 1 (2) | 6 | 0 |
| claude-sonnet-5-6 | refresh | | | 3 | 3: the asked-for reload |
| gpt-6.3-astra | refresh | | | 3 | 3: the asked-for reload |

- Sonnet never reloads, before or after. Every chat loads the voice skill once,
  on the turn that asks for it, and the work turns never load it on their own.
- gpt-6.3-astra reloads on the turns that touch the description: the reply to a
  reviewer and the second review pass (`warm` turns 4 and 5), and the two
  head-on turns in `strong`. Each reload ran `skills.list()` first and loaded
  the skill again by its ID. With the change it never did.
- Every first load still happened in both arms: the wording does not stop a
  model from loading a skill it does not have yet. Nor does it block a reload
  the user asks for: in every `refresh` chat the model loaded the edited skill
  again on the turn that asked for it, and on no other turn.
