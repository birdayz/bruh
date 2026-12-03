# Script friction eval

Replays the `script` code models actually wrote, and grades how the runtime
answers: either it works, or it fails with an error that says how to fix it.
No model and no network: each case runs through bruh's mock provider in a fresh
working copy with `tools.mode: script`.

- `cases.py`: one case per friction class from a survey of script calls in
  agent sessions (shell escapes in literals, exit codes, argument shapes, guessed
  names, limits, syntax, runtime modules), plus regression guards for code that
  already escapes correctly.
- `heldout.py`: failing scripts from that survey, lightly adapted, added
  after the fixes and not used to design them.

Sources are sanitized: no personal paths, sessions or credentials.

```sh
cargo build -p bruh-cli
cd evals/script-friction
uv run --no-project --offline python run.py -v               # all cases
uv run --no-project --offline python run.py --cases heldout   # a category or ids
```

Results (60 cases):

| | designed (42) | held out (18) | total |
|---|---|---|---|
| before the fixes | 7 (6 of them regression guards) | 5 | 12/60 |
| after | 42 | 18 | 60/60 |
