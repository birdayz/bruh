#!/usr/bin/env bash
# End-to-end check of community/bruh/manifest.json against a scripted model:
# renders the manifest with the board's own code (hlb/community.py), writes its
# config files the way the board's adapter does, runs the run command and the
# after_run export, and validates the trajectory with the board's validator
# (Harbor's ATIF schema plus hlb/trajectory_validation.py).
#
#   bench/hlb-community/e2e.sh <harness-leaderboard checkout> <bruh binary>
#
# The checkout is a clone of the Space
# (git clone --depth 1 https://huggingface.co/spaces/harness-hub/harness-leaderboard).
# Needs uv. The scripted model listens on 127.0.0.1:8787, the board's meter
# address. It runs a script call six times, reports 90% of the window so the
# next step compacts, then (after the summary) spawns a subagent and answers.
set -euo pipefail

hlb=$(cd "$1" && pwd)
bin=$(cd "$(dirname "$2")" && pwd)/$(basename "$2")
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'kill "${mock:-}" 2>/dev/null || true; rm -rf "$work"' EXIT
mkdir -p "$work/home" "$work/logs" "$work/install"
cp "$bin" "$work/install/bruh"
rm -rf "$hlb/community/bruh" && cp -r "$here/bruh" "$hlb/community/bruh"

py() { uv run --quiet --no-project --python 3.12 --with harbor==0.24.0 --with pydantic==2.14.1 --with pyyaml python "$@"; }

py - "$hlb" "$work" <<'EOF'
import json, sys
sys.path.insert(0, sys.argv[1])
from pathlib import Path
from hlb import community
hlb, work = Path(sys.argv[1]), Path(sys.argv[2])
folder = hlb / "community" / "bruh"
manifest = community.load(folder)
problems = community.check_schema(manifest, folder)
for p in problems:
    print(f"{p.level}: {p.message}"[:200])
assert not [p for p in problems if p.level == "error"], "check_schema failed"
assert not community.conformity_problems(community.bundle(folder)), "conformity failed"
limits = {"context_window": 100000, "max_output_tokens": 393216, "input_modalities": ["text", "image"], "strict_window": False}
plan = community.render(manifest, "org/Model-1", "high", limits, install=str(work / "install"), logs=str(work / "logs"))
(work / "files.sh").write_text(community.files_script(plan))
(work / "run.sh").write_text(plan["run"] + "\n")
(work / "after.sh").write_text("\n".join(plan["after_run"]) + "\n")
(work / "task_file").write_text(plan["task_file"])
EOF

printf 'Create /tmp/hlb-e2e with the word hello, then ask a helper agent for one word.\n' > "$(cat "$work/task_file")"
(cd "$work" && exec python3 "$here/mock_model.py" 8787 requests.jsonl 100000) & mock=$!
for _ in $(seq 100); do  # until it listens, at most 10 s
	python3 -c 'import socket; socket.create_connection(("127.0.0.1", 8787), 1)' 2>/dev/null && break
	kill -0 "$mock" 2>/dev/null || { echo "mock model exited" >&2; exit 1; }
	sleep 0.1
done
python3 -c 'import socket; socket.create_connection(("127.0.0.1", 8787), 1)' || { echo "mock model is not listening on 8787" >&2; exit 1; }
sandbox=(env -i PATH=/usr/bin:/bin HOME="$work/home" OPENAI_API_KEY=dummy-sandbox-key)
"${sandbox[@]}" bash "$work/files.sh"
"${sandbox[@]}" timeout 120 bash "$work/run.sh"
"${sandbox[@]}" bash "$work/after.sh"

py - "$hlb" "$work" <<'EOF'
import json, sys
sys.path.insert(0, sys.argv[1])
from pathlib import Path
from hlb.trajectory_validation import _problem
work = Path(sys.argv[2])
data = (work / "logs" / "trajectory.json").read_bytes()
assert _problem(data) is None, _problem(data)
t = json.loads(data)
compactions = sum(1 for s in t["steps"] if (s.get("extra") or {}).get("compaction"))
subagents = len(t.get("subagent_trajectories") or [])
requests = [json.loads(line)["body"] for line in (work / "requests.jsonl").read_text().splitlines()]
# The compaction summary goes out at the provider's default effort (no
# reasoning_effort, crates/core/src/compaction.rs); the meter sets the run's.
def summary(r):
    last = r["messages"][-1].get("content")
    return isinstance(last, str) and last.startswith("Summarize the earlier conversation")
efforts = {r.get("reasoning_effort") for r in requests if not summary(r)}
assert compactions >= 1 and subagents == 1, (compactions, subagents)
assert efforts == {"high"} and not any("max_tokens" in r for r in requests), (efforts,)
print(f"ok: valid ATIF, {len(t['steps'])} steps, {compactions} compaction, {subagents} subagent, "
      f"{len(requests)} model calls, all but the summary at reasoning_effort high, none with max_tokens")
EOF
