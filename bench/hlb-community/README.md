# Harness Leaderboard community submission

[`bruh/`](bruh/) is bruh's entry for the
[Harness Leaderboard](https://huggingface.co/spaces/harness-hub/harness-leaderboard)
in the board's community format: `community/bruh/manifest.json` and its logo,
read by the board's `hlb/community.py`. Submitting it is a pull request to
the Space that adds that folder; the board then runs its light evaluation
(`hlb/data/community_light.json`).

What the manifest pins and runs:

- the release archive `bruh_v<version>_linux_amd64.tar.gz` from
  [`release.yml`](../../.github/workflows/release.yml) (static musl binary), by
  sha256. **The sha256 is a placeholder until the release exists**: fill in
  GitHub's digest of the published asset (it equals the line in `SHA256SUMS`).
- `~/.bruh/config.yaml` with an `openai-compat` instance `hlb` pointed at the
  board's meter, the model's window as `context_window` and the run's effort
  as the only level; no reply limit (the meter supplies the longest reply).
- `bruh --prompt-stdin` with the session journal in the logs directory, then
  `bruh session atif` ([spec](../../docs/specs/session.md#trajectory-export-atif))
  to write `trajectory.json` (`trajectory: atif`).

Check, offline:

```sh
git clone --depth 1 https://huggingface.co/spaces/harness-hub/harness-leaderboard /tmp/hlb
bench/hlb-community/e2e.sh /tmp/hlb target/debug/bruh
```

`e2e.sh` runs the board's schema and conformity checks on the manifest,
renders it with the board's code, writes the config the way the board's
adapter does, runs bruh against [`mock_model.py`](mock_model.py) (script
calls, an automatic compaction, a subagent) and validates the exported
trajectory with the board's validator (Harbor 0.24.0's ATIF schema and
`hlb/trajectory_validation.py`).
