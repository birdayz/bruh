"""Offline tests for bench/tbench.py's reading and arithmetic.

    uv run --offline --no-project --with python-dotenv==1.2.4 python -m unittest bench.test_tbench

Synthetic Harbor trial directories, shaped like the real ones: a bruh trial with
the adapter's metadata, a Claude Code trial with an ATIF trajectory.
"""

import argparse
import importlib.util
import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("tbench", HERE / "tbench.py")
tbench = importlib.util.module_from_spec(spec)
sys.modules["tbench"] = tbench  # dataclasses resolve annotations through it
spec.loader.exec_module(tbench)

T0 = "2026-11-29T10:00:00+00:00"


def at(seconds):
    return f"2026-11-29T10:{seconds // 60:02d}:{seconds % 60:02d}+00:00"


STREAM = [
    {"type": "system", "subtype": "init"},
    {"type": "assistant", "timestamp": "2026-11-29T10:00:01Z",
     "message": {"content": [{"type": "tool_use", "id": "t1", "name": "Bash"}]}},
    {"type": "user", "timestamp": "2026-11-29T10:00:05Z",
     "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "is_error": True,
                              "content": "Exit code 1\nnope"}]}},
    {"type": "assistant", "timestamp": "2026-11-29T10:00:06Z",
     "message": {"content": [{"type": "tool_use", "id": "t2", "name": "Edit"}]}},
    {"type": "user", "timestamp": "2026-11-29T10:00:07Z",
     "message": {"content": [{"type": "tool_result", "tool_use_id": "t2", "is_error": True,
                              "content": [{"type": "text", "text": "<tool_use_error>String to replace not found</tool_use_error>"}]}]}},
    {"type": "result", "duration_ms": 9000, "duration_api_ms": 4000, "num_turns": 2},
]


def write_trial(job, name, arm, task, reward, *, agent_sec=60, exception=None, started=True,
                metadata=None, tokens=(1000, 800, 100), trajectory=None):
    trial = job / name
    (trial / "agent").mkdir(parents=True)
    result = {
        "task_name": f"terminal-bench/{task}",
        "trial_name": name,
        "config": {"agent": {"env": {"BENCH_ARM": arm}}, "task": {}},
        "agent_info": {"name": "bruh" if arm.startswith("bruh") else "claude-code", "version": "v1"},
        "verifier_result": {"rewards": {"reward": reward}} if reward is not None else None,
        "exception_info": {"exception_type": exception} if exception else None,
        "started_at": T0,
        "finished_at": at(agent_sec + 30),
        "agent_execution": {"started_at": T0, "finished_at": at(agent_sec)} if started else None,
        "agent_result": {
            "n_input_tokens": tokens[0], "n_cache_tokens": tokens[1], "n_output_tokens": tokens[2],
            "metadata": metadata or {},
        },
    }
    (trial / "result.json").write_text(json.dumps(result))
    if trajectory is not None:
        (trial / "agent" / "trajectory.json").write_text(json.dumps(trajectory))
        (trial / "agent" / "claude-code.txt").write_text("\n".join(json.dumps(e) for e in STREAM) + "\n")


def bruh_meta(steps=5, calls=None, errors=None, nested=None, nested_errors=None, timing=True):
    calls = calls or {"bash": 4}
    errors = errors or {}
    return {
        "model_ms": 30000 if timing else None, "tool_ms": 20000,
        "error_kinds": {"timeout": sum(errors.values())} if errors else {},
        "steps": steps, "cache_write": 100, "reasoning": 10, "auxiliary": {"cache_write": 0},
        "tool_calls": calls, "tool_errors": errors,
        "tool_call_total": sum(calls.values()), "tool_error_total": sum(errors.values()),
        "nested_calls": nested or {}, "nested_errors": nested_errors or {},
        "compactions": 0, "context_peak": 5000,
    }


ATIF = {
    "steps": [
        {"source": "user"},
        {"source": "agent", "llm_call_count": 1, "metrics": {
            "prompt_tokens": 10, "extra": {"cache_creation": {"ephemeral_1h_input_tokens": 100}}},
         "tool_calls": [{"function_name": "Bash"}, {"function_name": "Read"}],
         "observation": {"results": [{"extra": {"tool_result_is_error": True}}, {"extra": {}}]}},
        {"source": "agent", "llm_call_count": 1, "metrics": {
            "prompt_tokens": 20, "extra": {"cache_creation": {"ephemeral_1h_input_tokens": 50}}}},
    ],
    "final_metrics": {"total_steps": 4, "extra": {"total_cache_creation_input_tokens": 150}},
}


class Reading(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.run = self.tmp / "20261129-100000-core"
        job = self.run / "job"
        # bruh solves a and b, fails c; Claude Code solves a only.
        write_trial(job, "a__1", "bruh", "a", 1.0, agent_sec=100, metadata=bruh_meta(
            calls={"script": 2}, errors={"script": 1}, nested={"bash": 3, "edit": 2}, nested_errors={"edit": 1}))
        write_trial(job, "a__2", "claude-code", "a", 1.0, agent_sec=200, trajectory=ATIF)
        write_trial(job, "b__1", "bruh", "b", 1.0, agent_sec=50, metadata=bruh_meta())
        write_trial(job, "b__2", "claude-code", "b", 0.0, agent_sec=400, trajectory=ATIF)
        write_trial(job, "c__1", "bruh", "c", None, agent_sec=900, exception="AgentTimeoutError",
                    metadata=bruh_meta())
        write_trial(job, "c__2", "claude-code", "c", None, exception="ApiRateLimitError", trajectory=ATIF)
        # The environment never came up: reported, not scored.
        write_trial(job, "d__1", "bruh", "d", None, exception="EnvironmentStartTimeoutError", started=False)
        # Neither is a verifier that hung after the agent finished.
        write_trial(job, "e__1", "bruh", "e", None, exception="VerifierTimeoutError", metadata=bruh_meta())
        (job / "result.json").write_text(json.dumps({"id": "job-level, not a trial"}))
        (self.run / "manifest.json").write_text(json.dumps({
            "suite": "core", "dataset": {"name": "tb", "version": "sha256:x"}, "model": "m", "effort": "medium",
            "attempts": 1, "arms": {"claude-code": {}, "bruh": {}}, "source": {"commit": "abc"},
        }))

    def test_trials_read_both_shapes(self):
        trials = {(t.arm, t.task): t for t in tbench.load_trials(self.run)}
        self.assertEqual(len(trials), 8)
        self.assertFalse(trials[("bruh", "e")].valid)
        bruh = trials[("bruh", "a")]
        self.assertEqual(bruh.tokens, {"input": 1000, "cache_read": 800, "output": 100,
                                       "cache_write": 100, "reasoning": 10})
        self.assertEqual(bruh.calls_by_tool, {"script": 2, "script>bash": 3, "script>edit": 2})
        self.assertEqual(bruh.errors_by_tool, {"script": 1, "script>edit": 1})
        self.assertEqual(bruh.agent_sec, 100)
        claude = trials[("claude-code", "a")]
        self.assertEqual(claude.steps, 2)
        self.assertEqual(claude.tokens["cache_write_1h"], 150)
        self.assertEqual(claude.calls_by_tool, {"Bash": 1, "Read": 1})
        self.assertEqual(claude.errors_by_tool, {"Bash": 1})
        self.assertEqual(claude.tokens["cache_write"], 150)
        self.assertFalse(trials[("bruh", "d")].valid)
        # Model time is each harness's own measure; tool time result minus call.
        self.assertEqual((bruh.model_sec, bruh.tool_sec), (30.0, 20.0))
        self.assertEqual((claude.model_sec, claude.tool_sec), (4.0, 5.0))
        self.assertEqual(claude.failures, {"exit": 1, "edit": 1})
        self.assertEqual(bruh.failures, {"timeout": 1})

    def test_cost_units_weigh_cache_and_output(self):
        trial = tbench.Trial(run="r", arm="a", task="t", reward=1, valid=True, exception=None,
                             agent_sec=1, total_sec=1,
                             tokens={"input": 1000, "cache_read": 800, "cache_write": 100, "output": 100})
        self.assertAlmostEqual(trial.cost_units, 100 * 1 + 800 * 0.1 + 100 * 1.25 + 100 * 5)
        trial.tokens["cache_write_1h"] = 60  # one-hour entries cost more to write
        self.assertAlmostEqual(trial.cost_units, 100 * 1 + 800 * 0.1 + 40 * 1.25 + 60 * 2.0 + 100 * 5)

    def test_a_bruh_arm_with_one_hour_cache_writes_is_priced_for_an_hour(self):
        with tempfile.TemporaryDirectory() as tmp:
            job = Path(tmp) / "run" / "job-01"
            write_trial(job, "a__1", "bruh", "a", 1.0, metadata=bruh_meta())
            write_trial(job, "a__2", "bruh-1h", "a", 1.0, metadata=bruh_meta())
            path = job / "a__2" / "result.json"
            result = json.loads(path.read_text())
            result["config"]["agent"]["kwargs"] = {"config": {
                "providers": {"claude-subscription": {"default": {"cache_ttl": "1h"}}}}}
            path.write_text(json.dumps(result))
            five, hour = sorted(tbench.load_trials(Path(tmp) / "run"), key=lambda t: t.arm)
        self.assertNotIn("cache_write_1h", five.tokens)
        self.assertEqual(hour.tokens["cache_write_1h"], hour.tokens["cache_write"])
        self.assertAlmostEqual(hour.cost_units - five.cost_units, 100 * (2.0 - 1.25))

    def test_summary_scores_only_trials_that_ran(self):
        report = tbench.build_report([self.run])
        self.assertEqual(list(report["arms"]), ["claude-code", "bruh"])  # declared order
        bruh = report["arms"]["bruh"]
        self.assertEqual((bruh["trials"], bruh["valid"], bruh["infra_failures"]), (5, 3, 2))
        self.assertAlmostEqual(bruh["solve_rate"], 2 / 3)
        self.assertAlmostEqual(bruh["timeout_rate"], 1 / 3)
        self.assertEqual(bruh["error_rate"], 0)
        claude = report["arms"]["claude-code"]
        self.assertAlmostEqual(claude["solve_rate"], 1 / 3)
        self.assertAlmostEqual(claude["error_rate"], 1 / 3)
        self.assertEqual(claude["tool_error_rate"], 0.5)
        self.assertAlmostEqual(bruh["model_share"], 90 / (100 + 50 + 900))
        self.assertEqual(claude["failures"]["edit"], 3)  # three trials ran, one each
        lo, hi = bruh["solve_ci95"]
        self.assertLessEqual(lo, bruh["solve_rate"])
        self.assertGreaterEqual(hi, bruh["solve_rate"])

    def test_paired_comparison_against_the_first_arm(self):
        report = tbench.build_report([self.run])
        (name, c), = report["comparisons"].items()
        self.assertEqual(name, "bruh vs claude-code")
        self.assertEqual(c["tasks"], 3)
        self.assertAlmostEqual(c["delta_solve"], 1 / 3)
        self.assertEqual((c["better"], c["worse"]), (["b"], []))
        self.assertEqual(c["sign_test_p"], 1.0)
        # bruh: 100s and 50s against 200s and 400s on a and b; c is 900 against 60.
        self.assertLess(c["time_ratio"], 1.5)

    def test_intervals_are_repeatable(self):
        self.assertEqual(tbench.build_report([self.run])["arms"]["bruh"]["solve_ci95"],
                         tbench.build_report([self.run])["arms"]["bruh"]["solve_ci95"])

    def test_two_runs_compare_as_baseline_and_candidate(self):
        other = self.tmp / "20261129-120000-core"
        write_trial(other / "job", "a__1", "bruh", "a", 0.0, metadata=bruh_meta())
        write_trial(other / "job", "b__1", "bruh", "b", 0.0, metadata=bruh_meta())
        report = tbench.build_report([self.run, other], ["bruh"])
        self.assertEqual(list(report["arms"]), [f"{self.run.name}:bruh", f"{other.name}:bruh"])
        (name, c), = report["comparisons"].items()
        self.assertTrue(name.startswith(other.name))
        self.assertEqual(c["worse"], ["a", "b"])

    def test_render_does_not_fail_on_partial_data(self):
        text = tbench.render(tbench.build_report([self.run]))
        self.assertIn("| solve rate |", text)
        self.assertIn("bruh vs claude-code", text)
        self.assertIn("script>edit 2 (1 err)", text)
        empty = self.tmp / "empty"
        empty.mkdir()
        self.assertIn("no trials yet", tbench.render(tbench.build_report([empty])))


class Rereading(unittest.TestCase):
    def test_bruh_numbers_come_from_the_journal_when_it_is_there(self):
        with tempfile.TemporaryDirectory() as tmp:
            job = Path(tmp) / "run" / "job"
            # Metadata from an adapter that predates timing and failure kinds.
            old = {k: v for k, v in bruh_meta().items() if k not in ("model_ms", "tool_ms", "error_kinds")}
            write_trial(job, "a__1", "bruh", "a", 1.0, metadata=old)
            journal = job / "a__1" / "agent" / "bruh" / "session.jsonl"
            journal.parent.mkdir(parents=True)
            records = [
                {"kind": "batch", "data": [
                    {"kind": "item", "data": {"type": "tool_call", "id": "c1", "name": "bash", "args": "{}"}},
                    {"kind": "usage", "data": {"input": 10, "output": 2, "elapsed_ms": 2500, "ttft_ms": 400}},
                ]},
                {"kind": "item", "data": {"type": "tool_result", "id": "c1", "is_error": True,
                                          "output": "timed out after 120000ms",
                                          "elapsed": {"secs": 120, "nanos": 0}}},
            ]
            journal.write_text("\n".join(json.dumps(r) for r in records) + "\n")
            (trial,) = tbench.load_trials(Path(tmp) / "run")
        self.assertEqual((trial.model_sec, trial.tool_sec), (2.5, 120.0))
        self.assertEqual(trial.failures, {"timeout": 1})
        self.assertEqual(trial.steps, 1)


class BruhFailures(unittest.TestCase):
    def test_buckets(self):
        from bench.harbor.journal import error_kind
        cases = {
            ("bash", "timed out after 120000ms"): "timeout",
            ("bash", "building\n(timed out after 400ms and was stopped)"): "timeout",
            ("bash", "(timed out after 150ms and was stopped, no output)"): "timeout",
            ("bash", "ModuleNotFoundError: No module named 'run'\n(exit 1)"): "exit",
            ("bash", "(exit 2, no output)"): "exit",
            ("bash", "out of memory\n(killed by signal)"): "exit",
            ("bash", "Killed\n(exit 137, killed by SIGKILL; likely out of memory: the kernel's OOM "
                     "killer killed 1 process while it ran)"): "exit",
            ("bash", "(killed by SIGKILL, no output)"): "exit",
            ("bash", "(exit 2; likely out of memory: the kernel's OOM killer killed 2 processes "
                     "while it ran, no output)"): "exit",
            ("script", "Error: Killed (exit 137, killed by SIGKILL) at script.ts:3:1"): "exit",
            ("edit", "src/a.rs: `old` not found"): "edit",
            ("bash", "bad arguments: missing field `command`"): "rejected",
            ("read", "no such file"): "other",
            ("bash", "total 4\ndrwxr-xr-x . .."): "exit",  # clipped nested excerpt
            ("script", "Error: Traceback ... No module named 'run' (exit 1) at script.ts"): "exit",
            ("script", "Error: timed out after 120000ms at script.ts:19:14"): "timeout",
            ("script", "Error [ERR_NO_CRYPTO]: Node.js is not compiled with OpenSSL crypto"): "unsupported",
            ("script", " x Invalid characters after number ,---- 1 | return 8X.length"): "syntax",
            ("script", "Error: ENOENT: no such file or directory, open '/app/main.db-wal'"): "other",
        }
        for (name, output), kind in cases.items():
            with self.subTest(output=output):
                self.assertEqual(error_kind(name, output), kind)


class ClaudeCodeMode(unittest.TestCase):
    def test_scripts_are_direct_and_their_calls_nested(self):
        with tempfile.TemporaryDirectory() as tmp:
            job = Path(tmp) / "run" / "job"
            write_trial(job, "a__1", "claude-code-codemode", "a", 1.0, trajectory=ATIF)
            projects = job / "a__1" / "agent" / "sessions" / "projects" / "-app"
            projects.mkdir(parents=True)
            transcript = [
                {"type": "assistant", "message": {"content": [
                    {"type": "tool_use", "id": "toolu_01A", "name": "REPL", "input": {"code": "await $`false`"}}]}},
                {"type": "user", "message": {"content": [
                    {"type": "tool_result", "tool_use_id": "toolu_01A", "content": "(dispatched #1)"}]}},
                {"type": "assistant", "message": {"content": [
                    {"type": "tool_use", "id": "toolu_cc_1", "name": "Bash", "input": {"command": "false"}}]}},
                {"type": "user", "message": {"content": [
                    {"type": "tool_result", "tool_use_id": "toolu_cc_1", "is_error": True, "content": "Exit code 1"}]}},
            ]
            (projects / "s.jsonl").write_text("\n".join(json.dumps(e) for e in transcript) + "\n")
            (trial,) = tbench.load_trials(Path(tmp) / "run")
        self.assertEqual(trial.calls_by_tool, {"REPL": 1, "REPL>Bash": 1})
        self.assertEqual((trial.tool_calls, trial.tool_errors), (1, 0))
        self.assertEqual(trial.failures, {"script>exit": 1})


class ClaudeFailures(unittest.TestCase):
    def test_buckets_match_bruhs(self):
        cases = {
            ("Bash", "Exit code 127\nxxd: command not found"): "exit",
            ("Bash", "Command timed out after 2m 0.0s"): "timeout",
            ("Bash", "<tool_use_error>Blocked: sleep 100</tool_use_error>"): "rejected",
            ("Edit", "<tool_use_error>String to replace not found</tool_use_error>"): "edit",
            ("Read", "file is a directory"): "other",
        }
        for (name, content), kind in cases.items():
            with self.subTest(content=content):
                self.assertEqual(tbench.claude_failure(name, content), kind)


class Pruning(unittest.TestCase):
    def test_only_new_images_that_a_task_named_are_removed(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = Path(tmp)
            task = run / "cache" / "fix-git"
            task.mkdir(parents=True)
            (task / "task.toml").write_text('[environment]\ndocker_image = "alexgshaw/fix-git:1"\n')
            (run / "job" / "fix-git__1").mkdir(parents=True)
            (run / "job" / "fix-git__1" / "config.json").write_text(json.dumps({"task": {"path": str(task)}}))
            before = {"sha256:old": "alexgshaw/fix-git:1"}
            after = {"sha256:old": "alexgshaw/fix-git:1", "sha256:new": "alexgshaw/fix-git:1",
                     "sha256:other": "postgres:17"}
            with mock.patch.object(tbench, "docker_images", return_value=after), \
                 mock.patch.object(tbench.subprocess, "run") as run_cmd:
                tbench.prune(run, before)
            # The image that was here first keeps its ID: only the new pull goes,
            # and nothing a task did not name.
            self.assertEqual(run_cmd.call_args.args[0], ["docker", "image", "rm", "alexgshaw/fix-git:1"])

    def test_nothing_new_removes_nothing(self):
        with tempfile.TemporaryDirectory() as tmp, \
             mock.patch.object(tbench, "docker_images", return_value={"sha256:a": "x:1"}), \
             mock.patch.object(tbench.subprocess, "run") as run_cmd:
            tbench.prune(Path(tmp), {"sha256:a": "x:1"})
        run_cmd.assert_not_called()


class GuestKeyOptIn(unittest.TestCase):
    def test_runs_that_pass_the_key_into_containers_need_the_opt_in(self):
        import argparse
        with self.assertRaisesRegex(SystemExit, "allow-key-in-guest"):
            tbench.cmd_resume(argparse.Namespace(run="x", prune=False, lanes=None, allow_key_in_guest=False))
        tbench.require_guest_key_opt_in(argparse.Namespace(allow_key_in_guest=True))


class ProviderPreflight(unittest.TestCase):
    def test_only_selected_arms_need_their_keys_and_never_record_values(self):
        bruh = {"agent": "bench.harbor.bruh_agent:Bruh", "env": {"BRUH_PROVIDER": "Custom_2/work"},
                "kwargs": {"binary": "/tmp/custom-bruh", "provider_env": ["CUSTOM_TOKEN"]}}
        claude = {"agent": "bench.harbor.claude_code:ClaudeCode"}
        with mock.patch.dict(os.environ, {"CUSTOM_TOKEN": "fixture-canary"}, clear=True):
            self.assertEqual(tbench.credential_source({"custom": bruh}, "custom/model"), "env CUSTOM_TOKEN")
            with self.assertRaisesRegex(SystemExit, "set ANTHROPIC_API_KEY"):
                tbench.credential_source({"custom": bruh, "claude": claude}, "custom/model")
            self.assertEqual(tbench.credential_source({"custom": bruh, "claude": claude}, "custom/model", check=False),
                             "env ANTHROPIC_API_KEY, CUSTOM_TOKEN")
            bruh["env"]["CUSTOM_TOKEN"] = "fixture-canary"
            with self.assertRaisesRegex(SystemExit, "arm env is saved to disk"):
                tbench.credential_source({"custom": bruh}, "custom/model")

    def test_claude_code_on_the_subscription_needs_no_key_and_gets_the_mount(self):
        claude = {"agent": "bench.harbor.claude_code:ClaudeCode", "kwargs": {"subscription": True}}
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertEqual(tbench.credential_source({"cc": claude}, "anthropic/claude-sonnet-5-6"),
                             "no forwarded credential variables")
        self.assertTrue(tbench.claude_subscription({"cc": claude}, "anthropic/claude-sonnet-5-6"))
        self.assertFalse(tbench.claude_subscription({"cc": {"agent": claude["agent"]}}, "anthropic/claude-sonnet-5-6"))
        for name in tbench.CLAUDE_CODE_KEY_ENV:
            with self.subTest(name=name), self.assertRaisesRegex(SystemExit, "bypass the subscription sign-in"):
                tbench.credential_source({"cc": {**claude, "env": {name: "fixture"}}}, "anthropic/claude-sonnet-5-6")

    def test_another_harness_names_its_own_key(self):
        opencode = {"agent": "bench.harbor.opencode:BoardOpenCode", "credential_env": ["DEEPSEEK_API_KEY"]}
        with mock.patch.dict(os.environ, {"DEEPSEEK_API_KEY": "fixture-canary"}, clear=True):
            self.assertEqual(tbench.credential_source({"oc": opencode}, "deepseek/m"), "env DEEPSEEK_API_KEY")
        with mock.patch.dict(os.environ, {}, clear=True), self.assertRaisesRegex(SystemExit, "set DEEPSEEK_API_KEY"):
            tbench.credential_source({"oc": opencode}, "deepseek/m")


class Execute(unittest.TestCase):
    def setUp(self):
        for name in ("egress_control_support", "job_needs_egress_control", "remove_trial_containers"):
            patch = mock.patch.object(tbench, name, return_value=True)
            patch.start()
            self.addCleanup(patch.stop)

    def test_a_ready_run_records_its_images_per_job(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = Path(tmp)
            (run / "manifest.json").write_text(json.dumps({
                "jobs": ["job"], "ready": True, "ready_images": None, "suite": "core", "model": "m",
                "effort": "medium", "attempts": 1, "source": {"commit": "abc"},
                "dataset": {"name": "tb", "version": "sha256:x"}, "arms": {}}))
            (run / "job.json").write_text(json.dumps({"datasets": [{"task_names": ["tb/a"]}]}))
            ready = {"recipe": "r1", "images": {"a": {"base": "x:1", "ready": "tbench-ready-x:1", "id": "sha"}}}
            with mock.patch.object(tbench, "prepare_images", return_value=ready) as prepare, \
                 mock.patch.object(tbench, "harbor", return_value=0), \
                 mock.patch.object(tbench, "docker_images", return_value={}), \
                 mock.patch.object(tbench, "append_ledger"):
                self.assertEqual(tbench.execute(run, False), 0)
            self.assertEqual(prepare.call_args.args[1], ["a"])
            manifest = json.loads((run / "manifest.json").read_text())
            self.assertEqual(manifest["ready_images"]["images"]["a"]["ready"], "tbench-ready-x:1")


    def test_lanes_run_jobs_side_by_side_and_prune_only_their_own(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = Path(tmp)
            (run / "manifest.json").write_text(json.dumps({
                "jobs": ["job-01", "job-02"], "ready": False, "lanes": 2, "suite": "full", "model": "m",
                "effort": "medium", "attempts": 1, "source": {"commit": "abc"},
                "dataset": {"name": "tb", "version": "sha256:x"}, "arms": {}}))
            import threading
            both = threading.Barrier(2, timeout=5)

            def harbor(args, env):
                both.wait()  # deadlocks unless the two jobs run at once
                return 0
            with mock.patch.object(tbench, "harbor", side_effect=harbor), \
                 mock.patch.object(tbench, "docker_images", return_value={}), \
                 mock.patch.object(tbench, "prune") as prune, \
                 mock.patch.object(tbench, "append_ledger"):
                self.assertEqual(tbench.execute(run, True), 0)
            self.assertEqual(sorted(c.args[0].name for c in prune.call_args_list), ["job-01", "job-02"])


    def test_ready_build_and_prune_never_overlap_across_lanes(self):
        import threading

        for stage in ("trial", "cache prune"):
            with self.subTest(stage=stage), tempfile.TemporaryDirectory() as tmp:
                run = Path(tmp)
                jobs = ["job-01", "job-02"]
                (run / "manifest.json").write_text(json.dumps({
                    "jobs": jobs, "ready": True, "lanes": 2, "suite": "full", "model": "m",
                    "effort": "medium", "attempts": 1, "source": {"commit": "abc"},
                    "dataset": {"name": "tb", "version": "sha256:x"}, "arms": {}}))
                dirs = {}
                for i, job in enumerate(jobs):
                    (run / f"{job}.json").write_text(json.dumps({"datasets": [{"task_names": [job]}]}))
                    dirs[job] = task = run / f"task-{i}"
                    task.mkdir()
                    (task / "task.toml").write_text(f'[environment]\ndocker_image = "base:{i}"\n')
                events = []
                first_stage = threading.Event()
                building = threading.Event()
                contended = threading.Event()
                lock = threading.Lock()
                recipe = tbench.recipe([])

                class ObservedLock:
                    def __enter__(self):
                        if not lock.acquire(blocking=False):
                            contended.set()
                            lock.acquire()

                    def __exit__(self, *exc):
                        lock.release()

                def inspect(ref, fmt):
                    if 'tbench.recipe' in fmt:
                        return recipe if stage == "trial" and ref.endswith(":0") else None
                    return "sha"

                def dataset_tasks(dataset, env, tasks):
                    if tasks == [jobs[1]]:
                        self.assertTrue(first_stage.wait(5))
                    return dirs

                def harbor(args, env):
                    if stage == "trial" and Path(args[2]).stem == jobs[0]:
                        first_stage.set()
                        self.assertTrue(building.wait(5))
                    return 0

                def build(cmd, timeout):
                    self.assertTrue(lock.locked())
                    if stage == "trial":
                        building.set()
                        self.assertTrue(contended.wait(5), "trial lane never tried to acquire the image lock")
                    events.append("build done")
                    return tbench.subprocess.CompletedProcess(cmd, 0, "", "")

                def cache_prune():
                    self.assertTrue(lock.locked())
                    if stage == "cache prune" and not first_stage.is_set():
                        first_stage.set()
                        self.assertTrue(contended.wait(5), "second lane never tried to acquire the image lock")
                    events.append("cache prune")

                def prune(job_dir, before):
                    self.assertTrue(lock.locked())
                    events.append(f"task prune {job_dir.name}")

                def ready_prune(images, before):
                    self.assertTrue(lock.locked())
                    events.append("ready prune")
                    if stage == "trial" and images == [tbench.ready_name("base:0")]:
                        raise tbench.subprocess.TimeoutExpired(["docker", "image", "rm"], 120)

                with mock.patch.object(tbench, "READY_IMAGE_LOCK", ObservedLock()), \
                     mock.patch.object(tbench, "dataset_tasks", side_effect=dataset_tasks), \
                     mock.patch.object(tbench, "claude_versions", return_value=[]), \
                     mock.patch.object(tbench, "docker_inspect", side_effect=inspect), \
                     mock.patch.object(tbench, "run_docker_group", side_effect=build), \
                     mock.patch.object(tbench, "harbor", side_effect=harbor), \
                     mock.patch.object(tbench, "docker_images", return_value={}), \
                     mock.patch.object(tbench, "prune", side_effect=prune), \
                     mock.patch.object(tbench, "prune_ready", side_effect=ready_prune), \
                     mock.patch.object(tbench, "prune_build_cache", side_effect=cache_prune), \
                     mock.patch.object(tbench, "append_ledger"):
                    self.assertEqual(tbench.execute(run, True), 0)
                self.assertEqual(events[:2], ["build done", "cache prune"])
                expected = [f"task prune {job}" for job in jobs] + ["ready prune"] * 2
                if stage == "cache prune":
                    expected += ["build done", "cache prune"]
                self.assertCountEqual(events[2:], expected)


    def test_resume_checks_the_recorded_binary_before_launching_pending_jobs(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            binary = repo / "bruh"
            binary.write_bytes(b"first build")
            source = {"commit": "abc", "dirty": False, "diff_sha256": None}
            (repo / "bruh.json").write_text(json.dumps(source))
            start = argparse.Namespace(**vars(Parts.args("tb-only")), dry_run=False, allow_stale=False,
                                       label=None, note=None, no_ready=False, allow_key_in_guest=True,
                                       model="anthropic/test")
            start.prune = True

            def ready(plan, tasks, env, parallel):
                return {"recipe": "test", "images": {name: {"ready": f"ready:{name}"} for name in tasks}}

            def first_job(argv, env):
                self.assertEqual(env["BRUH_BINARY"], "")  # Harbor's dotenv cannot fill it.
                job = Path(argv[2]).with_suffix("")
                job.mkdir()
                (job / "result.json").write_text(json.dumps({"finished_at": "t", "n_total_trials": 0}))
                binary.write_bytes(b"replacement build")  # while a second job is queued
                return 0

            with mock.patch.dict(os.environ, {"ANTHROPIC_API_KEY": "test-key"}, clear=True), \
                 mock.patch.object(tbench, "ROOT", repo), \
                 mock.patch.object(tbench, "RUNS", repo / "runs"), \
                 mock.patch.object(tbench, "BINARY", binary), \
                 mock.patch.object(tbench, "load_suites", return_value=Parts.CFG), \
                 mock.patch.object(tbench, "dataset_tasks", return_value={}), \
                 mock.patch.object(tbench, "source_state", return_value=source), \
                 mock.patch.object(tbench, "check_nofile"), \
                 mock.patch.object(tbench.subprocess, "run", return_value=mock.Mock(stdout="mock")), \
                 mock.patch.object(tbench, "docker_images", return_value={}), \
                 mock.patch.object(tbench, "harbor", side_effect=first_job) as harbor, \
                 mock.patch.object(tbench, "prepare_images", side_effect=ready), \
                 mock.patch.object(tbench, "prune"), \
                 mock.patch.object(tbench, "prune_ready") as prune_ready, \
                 mock.patch.object(tbench, "append_ledger"), \
                 mock.patch("builtins.print") as output:
                expected = tbench.binary_digest(binary)
                self.assertEqual(tbench.cmd_run(start), 1)
                run, = (repo / "runs").iterdir()
                manifest = json.loads((run / "manifest.json").read_text())
                self.assertEqual(manifest["bruh_binary"]["sha256"], expected)
                self.assertEqual([c.args[0][2] for c in harbor.call_args_list], [str(run / "job-01.json")])
                prune_ready.assert_any_call(["ready:c"], {})  # Job 02 didn't launch but still built images.
                self.assertTrue(any("job-02 not run:" in c.args[0] and "Restore the original binary" in c.args[0]
                                    for c in output.call_args_list))
                args = argparse.Namespace(run=str(run), prune=False, lanes=None, allow_key_in_guest=True)
                harbor.reset_mock()
                harbor.side_effect = None
                harbor.return_value = 0
                with self.assertRaisesRegex(SystemExit, "has SHA-256.*Restore the original binary"):
                    tbench.cmd_resume(args)
                binary.unlink()
                with self.assertRaisesRegex(SystemExit, "is missing.*Restore the original binary"):
                    tbench.cmd_resume(args)
                harbor.assert_not_called()

                binary.write_bytes(b"first build")
                override = repo / "saved-bruh"
                override.write_bytes(b"replacement build")
                with mock.patch.dict(os.environ, {"BRUH_BINARY": override.name}):
                    with self.assertRaisesRegex(SystemExit, "saved-bruh has SHA-256"):
                        tbench.cmd_resume(args)
                    harbor.assert_not_called()
                    override.write_bytes(b"first build")
                    self.assertEqual(tbench.cmd_resume(args), 0)
                self.assertEqual([c.args[0][2] for c in harbor.call_args_list], [str(run / "job-02.json")])
                self.assertEqual(harbor.call_args.args[1]["BRUH_BINARY"], override.name)

                # The build is not needed for reporting finished trials but is
                # needed if a cancelled trial reopens a finished job.
                harbor.reset_mock()
                binary.unlink()
                (run / "job-02").mkdir()
                (run / "job-02/result.json").write_text(json.dumps({"finished_at": "t", "n_total_trials": 1}))
                trial = run / "job-02/cancelled"
                trial.mkdir()
                trial_result = trial / "result.json"
                trial_result.write_text("{}")
                self.assertEqual(tbench.cmd_resume(args), 0)
                trial_result.write_text(json.dumps({"exception_info": {"exception_type": "CancelledError"}}))
                with self.assertRaisesRegex(SystemExit, "is missing.*Restore the original binary"):
                    tbench.cmd_resume(args)
                harbor.assert_not_called()

    def test_resume_rejects_an_ambiguous_legacy_dotenv_binary(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            binary = repo / "bruh"
            binary.write_bytes(b"default build")
            alternate = repo / "dotenv-binary-canary"
            alternate.write_bytes(b"dotenv build")
            dotenv = repo / ".env.local"
            dotenv.write_text(f"export BRUH_BINARY='{alternate.name}'\n")
            (repo / "manifest.json").write_text(json.dumps({
                "jobs": ["job"], "suite": "core", "model": "anthropic/test", "effort": "medium",
                "attempts": 1, "source": {"commit": "abc"}, "dataset": {"name": "tb", "version": "sha256:x"},
                "arms": {"bruh": {"agent": "bench.harbor.bruh_agent:Bruh"}},
                "bruh_binary": {"sha256": tbench.binary_digest(binary)},
            }))
            args = argparse.Namespace(run=str(repo), prune=False, lanes=None, allow_key_in_guest=True)
            with mock.patch.dict(os.environ, {"ANTHROPIC_API_KEY": "test-key"}, clear=True), \
                 mock.patch.object(tbench, "ROOT", repo), \
                 mock.patch.object(tbench, "BINARY", binary), \
                 mock.patch.object(tbench, "docker_images", return_value={}), \
                 mock.patch.object(tbench, "harbor", return_value=0) as harbor, \
                 mock.patch.object(tbench, "append_ledger"), \
                 mock.patch("builtins.print") as output:
                with self.assertRaisesRegex(
                    SystemExit, r"\.env\.local defines BRUH_BINARY.*Verify the prior trial binary"
                ) as rejection:
                    tbench.cmd_resume(args)
                self.assertNotIn(alternate.name, str(rejection.exception))
                self.assertNotIn(alternate.name, str(output.call_args_list))
                self.assertNotIn("BRUH_BINARY", os.environ)
                dotenv.write_text("BRUH_BINARY=\n")
                with self.assertRaisesRegex(SystemExit, "defines BRUH_BINARY"):
                    tbench.cmd_resume(args)
                dotenv.write_text(f"BRUH_BINARY={alternate.name}\n")
                harbor.assert_not_called()
                with mock.patch.dict(os.environ, {"BRUH_BINARY": alternate.name}):
                    with self.assertRaisesRegex(SystemExit, "dotenv-binary-canary has SHA-256"):
                        tbench.cmd_resume(args)
                    harbor.assert_not_called()
                with mock.patch.dict(os.environ, {"BRUH_BINARY": binary.name}):
                    self.assertEqual(tbench.cmd_resume(args), 0)
                harbor.assert_called_once()
                self.assertEqual(harbor.call_args.args[1]["BRUH_BINARY"], binary.name)

                # Harbor ignores a bare declaration; unlike an empty assignment,
                # it could not have overridden the binary in the original run.
                harbor.reset_mock()
                dotenv.write_text("BRUH_BINARY\n")
                self.assertEqual(tbench.cmd_resume(args), 0)
                harbor.assert_called_once()
                self.assertEqual(harbor.call_args.args[1]["BRUH_BINARY"], "")

    def test_shell_binary_exempts_runs_with_an_arm_using_the_default(self):
        cfg = {**Parts.CFG, "arms": {**Parts.CFG["arms"], "default": {
            "agent": "bench.harbor.bruh_agent:Bruh", "env": {"BRUH_BINARY": ""},
        }}}
        args = argparse.Namespace(**vars(Parts.args("tb-only", "a")), dry_run=False, allow_stale=False,
                                  label=None, note=None, no_ready=True, allow_key_in_guest=True,
                                  model="anthropic/test")
        args.arms = "x,default"
        with tempfile.TemporaryDirectory() as tmp, \
             mock.patch.dict(os.environ, {"BRUH_BINARY": "shell-bruh", "ANTHROPIC_API_KEY": "test-key"}, clear=True), \
             mock.patch.object(tbench, "RUNS", Path(tmp)), \
             mock.patch.object(tbench, "load_suites", return_value=cfg), \
             mock.patch.object(tbench, "dataset_tasks", return_value={}), \
             mock.patch.object(tbench, "binary_state") as binary_state, \
             mock.patch.object(tbench, "source_state", return_value={"commit": "abc"}), \
             mock.patch.object(tbench, "check_nofile"), \
             mock.patch.object(tbench.subprocess, "run", return_value=mock.Mock(stdout="mock")), \
             mock.patch.object(tbench, "docker_images", return_value={}), \
             mock.patch.object(tbench, "harbor", return_value=0) as harbor, \
             mock.patch.object(tbench, "append_ledger"), \
             mock.patch("builtins.print"):
            self.assertEqual(tbench.cmd_run(args), 0)
            binary_state.assert_not_called()
            run, = Path(tmp).iterdir()
            self.assertIsNone(json.loads((run / "manifest.json").read_text())["bruh_binary"])
            harbor.assert_called_once()
            self.assertEqual(harbor.call_args.args[1]["BRUH_BINARY"], "shell-bruh")
            job = json.loads((run / "job.json").read_text())
            self.assertEqual(job["agents"][1]["env"]["BRUH_BINARY"], "")

    def test_a_finished_job_is_not_run_again(self):
        with tempfile.TemporaryDirectory() as tmp:
            job = Path(tmp) / "job-01"
            (job / "a__1").mkdir(parents=True)
            (job / "result.json").write_text(json.dumps({"finished_at": "t", "n_total_trials": 2}))
            (job / "a__1" / "result.json").write_text("{}")
            self.assertFalse(tbench.job_done(job))
            (job / "b__1").mkdir()
            (job / "b__1" / "result.json").write_text("{}")
            self.assertTrue(tbench.job_done(job))
            self.assertFalse(tbench.job_done(Path(tmp) / "job-02"))


    def test_cancelled_trials_are_dropped_for_a_rerun(self):
        with tempfile.TemporaryDirectory() as tmp:
            job = Path(tmp)
            for name, kind in (("a__1", "CancelledError"), ("b__1", "AgentTimeoutError"), ("c__1", None)):
                (job / name).mkdir()
                info = {"exception_type": kind} if kind else None
                (job / name / "result.json").write_text(json.dumps({"exception_info": info}))
            tbench.drop_cancelled(job)
            self.assertEqual(sorted(p.name for p in job.iterdir()), ["b__1", "c__1"])


    def test_a_job_whose_build_times_out_does_not_stop_the_others(self):
        for second_timeout in (True, False):
            with self.subTest(second_timeout=second_timeout), tempfile.TemporaryDirectory() as tmp:
                run = Path(tmp)
                (run / "manifest.json").write_text(json.dumps({
                    "jobs": ["job-01", "job-02"], "ready": True, "ready_images": None, "suite": "full", "model": "m",
                    "effort": "medium", "attempts": 1, "source": {"commit": "abc"},
                    "dataset": {"name": "tb", "version": "sha256:x"}, "arms": {}}))
                dirs = {}
                for i, name in enumerate(("job-01", "job-02")):
                    (run / f"{name}.json").write_text(json.dumps({"datasets": [{"task_names": [name]}]}))
                    dirs[name] = task = run / f"task-{i}"
                    task.mkdir()
                    (task / "task.toml").write_text(f'[environment]\ndocker_image = "base:{i}"\n')
                recipe = tbench.recipe([])

                def inspect(ref, fmt):
                    return (recipe if ref.endswith(":1") else None) if 'tbench.recipe' in fmt else "sha"

                timeout = tbench.subprocess.TimeoutExpired(["docker", "build"], 900)
                retry = timeout if second_timeout else tbench.subprocess.CompletedProcess([], 1, "", "bad mirror")
                with mock.patch.object(tbench, "dataset_tasks", return_value=dirs), \
                     mock.patch.object(tbench, "claude_versions", return_value=[]), \
                     mock.patch.object(tbench, "docker_inspect", side_effect=inspect), \
                     mock.patch.object(tbench.subprocess, "run") as docker, \
                     mock.patch.object(tbench, "run_docker_group", side_effect=[timeout, retry]) as build, \
                     mock.patch.object(tbench, "harbor", return_value=0) as harbor, \
                     mock.patch.object(tbench, "docker_images", return_value={}), \
                     mock.patch.object(tbench, "append_ledger"):
                    self.assertEqual(tbench.execute(run, False), 1)
                docker.assert_not_called()  # No fallback tag.
                self.assertEqual(build.call_count, 2)
                self.assertEqual(build.call_args_list[0], build.call_args_list[1])
                command, budget = build.call_args.args
                self.assertEqual(budget, 15 * 60)
                self.assertEqual(command[:5], ["docker", "build", "-q", "-t", tbench.ready_name("base:0")])
                self.assertEqual([c.args[0][2] for c in harbor.call_args_list], [str(run / "job-02.json")])


class ReadyBuildTimeout(unittest.TestCase):
    def test_pipe_holding_child_dies_before_retry(self):
        with tempfile.TemporaryDirectory() as tmp:
            command = [sys.executable, "-c", """
import fcntl, subprocess, sys
from pathlib import Path
marker = Path(sys.argv[1])
lock = sys.argv[2]
if marker.exists():
    # The first command's grandchild must release the lock when killed.
    with open(lock, 'w') as file:
        fcntl.flock(file, fcntl.LOCK_EX)
else:
    subprocess.Popen([sys.executable, '-c', '''
import fcntl, sys, time
from pathlib import Path
with open(sys.argv[2], 'w') as file:
    fcntl.flock(file, fcntl.LOCK_EX)
    Path(sys.argv[1]).touch()
    time.sleep(30)
''', str(marker), lock])
    # Exit before the grandchild, like a CLI that leaves its plugin's pipes open.
""", str(Path(tmp) / "first"), str(Path(tmp) / "lock")]
            # Advance the runner's clock only after the grandchild holds the
            # lock. Later clock reads stay advanced for the retry's new budget.
            fired = False

            def clock():
                nonlocal fired
                fired |= Path(tmp, "first").exists()
                return time.monotonic() + (60 if fired else 0)

            with mock.patch.object(tbench, "time", mock.Mock(monotonic=clock)), \
                 mock.patch.object(tbench, "READY_BUILD_TIMEOUT", 10), mock.patch("sys.stderr") as stderr:
                done = tbench.build_with_timeout_retry(command, "ready:x")
            self.assertEqual(done.returncode, 0)
            logged = "".join(c.args[0] for c in stderr.write.call_args_list)
            self.assertIn("building ready:x timed out after", logged)
            self.assertIn("retrying once", logged)


    def test_stopping_kills_the_pipe_holding_build_group(self):
        import fcntl
        from concurrent.futures import ThreadPoolExecutor

        with tempfile.TemporaryDirectory() as tmp:
            ready = Path(tmp) / "ready"
            lock = Path(tmp) / "lock"
            grandchild = """
import fcntl, sys, time
from pathlib import Path
with open(sys.argv[2], 'w') as file:
    fcntl.flock(file, fcntl.LOCK_EX)
    Path(sys.argv[1]).touch()
    time.sleep(20)
"""
            command = [sys.executable, "-c", """
import subprocess, sys
subprocess.Popen([sys.executable, '-c', *sys.argv[1:]])
""", grandchild, str(ready), str(lock)]

            def stop_once_the_grandchild_is_ready():
                deadline = time.monotonic() + 5
                while not ready.exists() and time.monotonic() < deadline:
                    time.sleep(0.01)
                self.assertTrue(ready.exists(), "the pipe holder never started")
                tbench.STOPPING.set()

            try:
                with ThreadPoolExecutor(1) as pool:
                    stopper = pool.submit(stop_once_the_grandchild_is_ready)
                    done = tbench.run_docker_group(command, timeout=8)
                    stopper.result()
            finally:
                tbench.STOPPING.clear()
            self.assertEqual(done.returncode, 128 + tbench.signal.SIGTERM)
            self.assertEqual(done.stderr, "the run is stopping")
            # killpg sends the signal before context exit but the kernel can
            # finish tearing down the grandchild just after the leader is reaped.
            with lock.open() as file:
                deadline = time.monotonic() + 2
                while True:
                    try:
                        fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        break
                    except BlockingIOError:
                        if time.monotonic() >= deadline:
                            self.fail("the grandchild still holds the lock after STOPPING")
                        time.sleep(0.01)


class PullImage(unittest.TestCase):
    def run_pulls(self, outcomes):
        calls, sleeps = [], []

        def run(cmd, **kwargs):
            calls.append(cmd)
            code, err = outcomes[len(calls) - 1]
            return mock.Mock(returncode=code, stdout="", stderr=err)
        with mock.patch.object(tbench, "run_docker_group", side_effect=lambda cmd, _: run(cmd)), \
             mock.patch.object(tbench.STOPPING, "wait", side_effect=lambda t: sleeps.append(t) or False), \
             mock.patch("sys.stderr") as stderr:
            try:
                tbench.pull_image("x:1", delays=(1, 2))
            finally:
                logged = "".join(c.args[0] for c in stderr.write.call_args_list)
        return calls, sleeps, logged

    def test_a_pull_that_fails_for_a_moment_is_tried_again(self):
        calls, sleeps, logged = self.run_pulls([(1, "net/http: TLS handshake timeout"), (0, "")])
        self.assertEqual(calls, [["docker", "pull", "-q", "x:1"]] * 2)
        self.assertEqual(sleeps, [1])
        self.assertIn("TLS handshake timeout", logged)

    def test_a_pull_that_keeps_failing_stops_only_its_job_and_says_why(self):
        with self.assertRaisesRegex(tbench.ReadyImageError, "failed 3 times: toomanyrequests"):
            self.run_pulls([(1, "toomanyrequests")] * 3)

    def test_preparing_a_missing_image_pulls_through_the_retrying_pull(self):
        with tempfile.TemporaryDirectory() as tmp:
            task = Path(tmp) / "a"
            task.mkdir()
            (task / "task.toml").write_text('[environment]\ndocker_image = "x:1"\n')
            plan = {"dataset": {"name": "tb"}}
            with mock.patch.object(tbench, "dataset_tasks", return_value={"a": task}), \
                 mock.patch.object(tbench, "claude_versions", return_value=[]), \
                 mock.patch.object(tbench, "docker_inspect", return_value=None), \
                 mock.patch.object(tbench, "pull_image", side_effect=tbench.ReadyImageError("down")) as pull, \
                 mock.patch.object(tbench.subprocess, "run") as run, mock.patch.object(tbench.STOPPING, "wait", return_value=False), mock.patch("sys.stderr"), \
                 self.assertRaisesRegex(tbench.ReadyImageError, "down"):
                tbench.prepare_images(plan, ["a"], {})
            pull.assert_called_once_with("x:1")
            run.assert_not_called()

    def test_a_pull_is_tried_once_per_delay_plus_one(self):
        calls = []

        def run(cmd, **kwargs):
            calls.append(cmd)
            return mock.Mock(returncode=1, stdout="", stderr="")
        with mock.patch.object(tbench, "run_docker_group", side_effect=lambda cmd, _: run(cmd)), mock.patch.object(tbench.STOPPING, "wait", return_value=False) as sleep, \
             mock.patch("sys.stderr"), self.assertRaisesRegex(tbench.ReadyImageError, "exit status 1"):
            tbench.pull_image("x:1", delays=(5, 7))
        self.assertEqual(len(calls), 3)
        self.assertEqual([c.args[0] for c in sleep.call_args_list], [5, 7])


class EgressProbe(unittest.TestCase):
    def probe(self, outcomes, delays=(1, 2)):
        calls, sleeps = [], []

        def run(cmd, **kwargs):
            calls.append(kwargs.get("timeout"))
            outcome = outcomes[len(calls) - 1]
            if outcome == "timeout":
                raise tbench.subprocess.TimeoutExpired(cmd, kwargs.get("timeout"))
            code, err = outcome
            return mock.Mock(returncode=code, stdout="", stderr=err)
        with mock.patch.object(tbench, "egress_probe_command", return_value=["docker", "run", "probe"]), \
             mock.patch.object(tbench.subprocess, "run", side_effect=run), \
             mock.patch.object(tbench.STOPPING, "wait", side_effect=lambda t: sleeps.append(t) or False), mock.patch("sys.stderr"):
            result = tbench.egress_control_support(timeout=9, delays=delays)
        return result, calls, sleeps

    def test_a_probe_that_times_out_is_asked_again_rather_than_read_as_no(self):
        result, calls, sleeps = self.probe(["timeout", (0, "")])
        self.assertIs(result, True)
        self.assertEqual(calls, [9, 9])
        self.assertEqual(sleeps, [1])

    def test_a_kernel_without_the_rule_is_a_no_at_once(self):
        result, calls, sleeps = self.probe([(1, "")])
        self.assertIs(result, False)
        self.assertEqual((len(calls), sleeps), (1, []))

    def test_a_probe_that_never_answers_stops_the_job_and_says_why(self):
        with self.assertRaisesRegex(tbench.EgressProbeError, "failed 3 times: Cannot connect to the Docker daemon"):
            self.probe(["timeout", (125, "x"), (125, "Cannot connect to the Docker daemon")])
        with self.assertRaisesRegex(tbench.EgressProbeError, "no answer within 9s"):
            self.probe(["timeout"] * 3)

    def test_harbor_takes_the_answer_instead_of_probing(self):
        with tempfile.TemporaryDirectory() as tmp:
            docker = Path(tmp, "harbor", "environments", "docker")
            docker.mkdir(parents=True)
            for d in (Path(tmp, "harbor"), Path(tmp, "harbor", "environments"), docker):
                (d / "__init__.py").write_text("")
            (docker / "docker.py").write_text(
                "class DockerEnvironment:\n"
                "    @classmethod\n"
                "    def _egress_control_kernel_support(cls):\n"
                "        raise SystemExit('probed')\n")
            Path(tmp, "harbor", "cli").mkdir()
            (Path(tmp, "harbor", "cli") / "__init__.py").write_text("")
            (Path(tmp, "harbor", "cli") / "main.py").write_text(
                "import sys\n"
                "from harbor.environments.docker.docker import DockerEnvironment\n"
                "def app():\n"
                "    sys.exit(0 if DockerEnvironment()._egress_control_kernel_support() is (sys.argv[1] == '1') else 3)\n")
            for answer in ("1", "0"):
                env = {**os.environ, "PYTHONPATH": tmp, tbench.EGRESS_ENV: answer}
                with self.subTest(answer=answer):
                    self.assertEqual(tbench.harbor([answer], env), 0)
            env = {k: v for k, v in os.environ.items() if k != tbench.EGRESS_ENV}
            done = tbench.subprocess.run([sys.executable, "-c", tbench.HARBOR_MAIN, "1"], cwd=tbench.ROOT,
                                         env={**env, "PYTHONPATH": tmp}, capture_output=True, text=True)
            self.assertIn("probed", done.stderr)


try:
    from harbor.environments.docker.docker import DockerEnvironment as HarborDocker
except ImportError:
    HarborDocker = None


@unittest.skipIf(HarborDocker is None, "needs harbor (just bench-test)")
class EgressAgainstHarbor(unittest.TestCase):
    def test_the_probe_is_harbors_and_the_launcher_answers_it(self):
        command = tbench.egress_probe_command()
        self.assertEqual(command[-1], HarborDocker._EGRESS_CONTROL_KERNEL_PROBE_SCRIPT)
        self.assertIn(HarborDocker._EGRESS_CONTROL_KERNEL_PROBE_IMAGE, command)
        check = tbench.HARBOR_MAIN.replace(
            "from harbor.cli.main import app\napp()\n",
            "from harbor.environments.docker.docker import DockerEnvironment as D\n"
            "print(D._egress_control_kernel_support())\n")
        for answer, printed in (("1", "True"), ("0", "False")):
            done = tbench.subprocess.run([sys.executable, "-c", check], capture_output=True, text=True,
                                         env={**os.environ, tbench.EGRESS_ENV: answer})
            self.assertEqual(done.stdout.strip(), printed, done.stderr)


class ExecuteEgress(unittest.TestCase):
    def run_two_jobs(self, probe, needs=True):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        run = Path(tmp.name)
        (run / "manifest.json").write_text(json.dumps({
            "jobs": ["job-01", "job-02"], "ready": False, "suite": "full", "model": "m",
            "effort": "medium", "attempts": 1, "source": {"commit": "abc"},
            "dataset": {"name": "tb", "version": "sha256:x"}, "arms": {}}))
        with mock.patch.object(tbench, "egress_control_support", side_effect=probe) as asked, \
             mock.patch.object(tbench, "job_needs_egress_control", return_value=needs), \
             mock.patch.object(tbench, "harbor", return_value=0) as harbor, \
             mock.patch.object(tbench, "docker_images", return_value={}), \
             mock.patch.object(tbench, "append_ledger"), mock.patch("sys.stderr"):
            code = tbench.execute(run, False, lanes=1)
        self.asked = asked.call_count
        return code, harbor.call_args_list

    def test_jobs_harbor_will_not_ask_about_are_not_probed(self):
        code, calls = self.run_two_jobs([tbench.EgressProbeError("no answer")] * 2, needs=False)
        self.assertEqual((code, self.asked), (0, 0))
        self.assertEqual([tbench.EGRESS_ENV in c.args[1] for c in calls], [False, False])

    def test_the_gate_runs_before_any_job_for_every_job_left_to_run(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = Path(tmp)
            (run / "manifest.json").write_text(json.dumps({
                "jobs": ["job-01", "job-02", "job-03"], "ready": False, "suite": "full", "model": "m",
                "effort": "medium", "attempts": 1, "source": {"commit": "abc"},
                "dataset": {"name": "tb", "version": "sha256:x"}, "arms": {}}))
            for name, kind in (("job-01", None), ("job-03", "CancelledError")):
                (run / name / "a__1").mkdir(parents=True)
                (run / name / "result.json").write_text(json.dumps({"finished_at": "t", "n_total_trials": 1}))
                info = {"exception_type": kind} if kind else None
                (run / name / "a__1" / "result.json").write_text(json.dumps({"exception_info": info}))
            events = []
            with mock.patch.object(tbench, "job_needs_egress_control",
                                   side_effect=lambda m, r, name, env: events.append(("gate", name)) or True), \
                 mock.patch.object(tbench, "egress_control_support", return_value=True), \
                 mock.patch.object(tbench, "harbor",
                                   side_effect=lambda args, env: events.append(("run", env[tbench.EGRESS_ENV])) or 0), \
                 mock.patch.object(tbench, "docker_images", return_value={}), \
                 mock.patch.object(tbench, "append_ledger"), mock.patch("sys.stderr"):
                self.assertEqual(tbench.execute(run, False, lanes=2), 0)
            # job-01 is done; job-03 was reopened by its cancelled trial and is probed like job-02.
            self.assertEqual(events[:2], [("gate", "job-02"), ("gate", "job-03")])
            self.assertEqual(sorted(events[2:]), [("run", "1"), ("run", "1")])

    def test_a_job_is_probed_when_one_of_its_tasks_restricts_the_network(self):
        with tempfile.TemporaryDirectory() as tmp:
            run = Path(tmp)
            for name in ("a", "b"):
                Path(tmp, name).mkdir()
            Path(tmp, "a", "task.toml").write_text('[agent]\nnetwork_mode = "public"\n')
            Path(tmp, "b", "task.toml").write_text('[agent]\nnetwork_mode = "allowlist"\n')
            dirs = {"a": Path(tmp, "a"), "b": Path(tmp, "b")}
            manifest = {"dataset": {"name": "tb"}, "job_datasets": {"job-02": {"name": "swe"}}}
            (run / "job-01.json").write_text(json.dumps({"datasets": [{"task_names": ["tb/a"]}]}))
            (run / "job-02.json").write_text(json.dumps({"datasets": [{"task_names": ["swe/b"]}]}))
            (run / "job-03.json").write_text(json.dumps({"datasets": [{"task_names": None}]}))
            with mock.patch.object(tbench, "dataset_tasks", return_value=dirs) as tasks:
                self.assertFalse(tbench.job_needs_egress_control(manifest, run, "job-01", {}))
                self.assertTrue(tbench.job_needs_egress_control(manifest, run, "job-02", {}))
                self.assertTrue(tbench.job_needs_egress_control(manifest, run, "job-03", {}))
            self.assertEqual([c.args[0]["name"] for c in tasks.call_args_list], ["tb", "swe", "tb"])
            self.assertEqual([c.args[2] for c in tasks.call_args_list], [["a"], ["b"], None])
            with mock.patch.object(tbench, "dataset_tasks", side_effect=SystemExit("download failed")), \
                 mock.patch("sys.stderr"):
                self.assertTrue(tbench.job_needs_egress_control(manifest, run, "job-01", {}))

    def test_which_tasks_need_egress_control(self):
        with tempfile.TemporaryDirectory() as tmp:
            def task(name, text):
                Path(tmp, name).mkdir()
                Path(tmp, name, "task.toml").write_text(text)
                return Path(tmp, name)
            public = task("public", '[agent]\nnetwork_mode = "public"\n[environment]\ncpus = 1\n')
            allow = task("allow", '[agent]\nnetwork_mode = "allowlist"\nallowed_hosts = ["x"]\n')
            offline = task("offline", '[environment]\nallow_internet = false\n')
            verifier = task("verifier", '[[steps]]\n[steps.verifier]\nnetwork_mode = "no-network"\n')
            self.assertFalse(tbench.needs_egress_control([public]))
            for d in (allow, offline, verifier):
                with self.subTest(task=d.name):
                    self.assertTrue(tbench.needs_egress_control([public, d]))

    def test_harbor_gets_the_probes_answer(self):
        code, calls = self.run_two_jobs([True, False])
        self.assertEqual(code, 0)
        self.assertEqual([c.args[1][tbench.EGRESS_ENV] for c in calls], ["1", "0"])

    def test_a_job_whose_probe_never_answers_is_not_run_and_the_others_are(self):
        code, calls = self.run_two_jobs([tbench.EgressProbeError("no answer"), True])
        self.assertEqual(code, 1)
        self.assertEqual([c.args[0][2].endswith("job-02.json") for c in calls], [True])


class LeftContainers(unittest.TestCase):
    def setUp(self):
        self.addCleanup(tbench.STOPPING.clear)

    def test_compose_prefixes_are_sanitized_as_harbor_sanitizes(self):
        self.assertEqual(tbench.compose_prefix("Foo.Bar__X9"), "foo-bar__x9__")
        self.assertEqual(tbench.compose_prefix("_a"), "0_a__")

    def test_only_this_runs_trials_lose_their_containers_and_networks(self):
        listings = {
            "ps": "c1\ta__x1__env\nc2\ta__x10__env\nc3\tother__y__env\nc4\tb__z__verifier__k\n",
            "network": "n1\ta__x1__env\nn2\tother__y__env\n",
        }
        calls = []

        def run(cmd, **kwargs):
            calls.append(cmd)
            return mock.Mock(returncode=0, stdout=listings.get(cmd[1], ""), stderr="")
        with mock.patch.object(tbench.subprocess, "run", side_effect=run), mock.patch("sys.stderr"):
            tbench.remove_trial_containers([Path("/r/job-01/a__X1"), Path("/r/infra-excluded/b__Z")])
        self.assertIn(["docker", "rm", "-f", "c1", "c4"], calls)
        self.assertIn(["docker", "network", "rm", "n1"], calls)
        self.assertEqual(len(calls), 4)

    def test_no_trials_no_docker(self):
        with mock.patch.object(tbench.subprocess, "run") as run:
            tbench.remove_trial_containers([])
        run.assert_not_called()

    def test_trial_dirs_are_trials_only_excluded_ones_too(self):
        with tempfile.TemporaryDirectory() as tmp:
            for p in ("job-01/a__1", "infra-excluded/job-04-x/b__2", "infra-excluded/c__3"):
                Path(tmp, p).mkdir(parents=True)
                Path(tmp, p, "lock.json").write_text("{}")
                Path(tmp, p, "config.json").write_text(json.dumps({"trial_name": Path(p).name}))
            Path(tmp, "job-01", "lock.json").write_text("{}")  # harbor's job directory
            Path(tmp, "job-01", "config.json").write_text(json.dumps({"job_name": "job-01"}))
            Path(tmp, "job-01", "b__9").mkdir()
            Path(tmp, "job-01", "b__9", "config.json").write_text("{not json")  # half-written
            self.assertEqual(sorted(p.name for p in tbench.trial_dirs(Path(tmp))), ["a__1", "b__2", "c__3"])

    def run_jobs(self, harbor, jobs=("job-01",)):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        run = Path(tmp.name)
        (run / "manifest.json").write_text(json.dumps({
            "jobs": list(jobs), "ready": False, "suite": "full", "model": "m",
            "effort": "medium", "attempts": 1, "source": {"commit": "abc"},
            "dataset": {"name": "tb", "version": "sha256:x"}, "arms": {}}))
        for job in jobs:
            trial = run / job / f"{job}-task__1"
            trial.mkdir(parents=True)
            (trial / "lock.json").write_text("{}")
            (trial / "config.json").write_text(json.dumps({"trial_name": trial.name}))
        self.swept, self.ran = [], []

        def fake_harbor(args, env):
            self.ran.append(Path(args[2]).stem)
            return harbor()
        with mock.patch.object(tbench, "remove_trial_containers",
                               side_effect=lambda trials: self.swept.append(sorted(t.name for t in trials))), \
             mock.patch.object(tbench, "job_needs_egress_control", return_value=False), \
             mock.patch.object(tbench, "harbor", side_effect=fake_harbor), \
             mock.patch.object(tbench, "docker_images", return_value={}), \
             mock.patch.object(tbench, "append_ledger"), mock.patch("sys.stderr"):
            return tbench.execute(run, False, lanes=1)

    def test_containers_are_swept_before_after_each_job_and_at_the_end(self):
        self.assertEqual(self.run_jobs(lambda: 0), 0)
        self.assertEqual(self.swept, [["job-01-task__1"]] * 3)

    def stop_signal(self, times, signum=None):
        import signal

        def harbor():
            for _ in range(times):  # systemctl stop, and `uv run` forwarding it
                os.kill(os.getpid(), signum or signal.SIGTERM)
            # harbor ends of its own signal, after tbench's handler has run
            self.assertTrue(tbench.STOPPING.wait(5))
            return 1
        return harbor

    def test_a_stopped_run_sweeps_after_its_job_and_ends_143(self):
        import signal
        before = signal.getsignal(signal.SIGTERM)
        for times in (1, 2, 5):
            with self.subTest(sigterms=times):
                tbench.STOPPING.clear()
                self.assertEqual(self.run_jobs(self.stop_signal(times)), 143)
                # start, after the job (its lane), at the end, in that order
                self.assertEqual(self.swept, [["job-01-task__1"]] * 3)
                self.assertIs(signal.getsignal(signal.SIGTERM), before)

    def test_interrupted_run_ends_130_without_starting_another_job(self):
        import signal

        before = signal.getsignal(signal.SIGINT)
        code = self.run_jobs(self.stop_signal(1, signal.SIGINT), jobs=("job-01", "job-02"))
        self.assertEqual(code, 130)
        self.assertEqual(self.ran, ["job-01"])
        self.assertIs(signal.getsignal(signal.SIGINT), before)

    def test_interrupted_prepare_ends_130(self):
        import signal

        def prepare(*args, **kwargs):
            os.kill(os.getpid(), signal.SIGINT)
            self.assertTrue(tbench.STOPPING.is_set())
            raise tbench.ReadyImageError("the run is stopping")

        before = signal.getsignal(signal.SIGINT)
        with mock.patch.object(tbench, "load_suites"), \
             mock.patch.object(tbench, "resolve", return_value={"dataset": {}, "tasks": "*"}), \
             mock.patch.object(tbench, "prepare_images", side_effect=prepare):
            self.assertEqual(tbench.cmd_prepare(argparse.Namespace(parallel=1)), 130)
        self.assertIs(signal.getsignal(signal.SIGINT), before)

    def test_no_job_starts_after_a_stop(self):
        code = self.run_jobs(self.stop_signal(1), jobs=("job-01", "job-02"))
        self.assertEqual(code, 143)
        self.assertEqual(self.ran, ["job-01"])

    def test_harbor_is_not_started_once_stopping(self):
        tbench.STOPPING.set()
        with mock.patch.object(tbench.subprocess, "Popen") as popen:
            self.assertEqual(tbench.harbor(["run"], {}), 143)
        popen.assert_not_called()

    def fake_process(self, ends_of_its_own_after=None):
        process = mock.Mock()
        state = {"waits": 0, "code": None}

        def wait(timeout=None):
            state["waits"] += 1
            if ends_of_its_own_after is not None and state["waits"] > ends_of_its_own_after:
                return 1
            if state["code"] is not None:
                state["after"] += 1
                if state["after"] >= 3:  # a few seconds of teardown after the SIGTERM
                    return state["code"]
            raise tbench.subprocess.TimeoutExpired("harbor", timeout)
        state["after"] = 0
        process.wait.side_effect = wait
        process.terminate.side_effect = lambda: state.update(code=143)
        return process

    def stopping_after_start(self, stopping):
        calls = iter([False])
        stopping.is_set.side_effect = lambda: next(calls, True)

    def test_a_harbor_that_missed_the_stop_is_sent_one_after_the_grace(self):
        process = self.fake_process()
        tbench.STOPPING.set()
        with mock.patch.object(tbench, "STOPPING") as stopping, \
             mock.patch.object(tbench, "HARBOR_STOP_GRACE", 0), \
             mock.patch.object(tbench.subprocess, "Popen", return_value=process):
            self.stopping_after_start(stopping)  # set after it started
            self.assertEqual(tbench.harbor(["run"], {}), 143)
        process.terminate.assert_called_once_with()

    def test_a_harbor_that_ends_of_its_own_sigterm_is_not_signalled_again(self):
        process = self.fake_process(ends_of_its_own_after=2)
        with mock.patch.object(tbench, "STOPPING") as stopping, \
             mock.patch.object(tbench, "HARBOR_STOP_GRACE", 60), \
             mock.patch.object(tbench.subprocess, "Popen", return_value=process):
            self.stopping_after_start(stopping)
            self.assertEqual(tbench.harbor(["run"], {}), 1)
        process.terminate.assert_not_called()

    def test_retries_stop_waiting_once_stopping(self):
        tbench.STOPPING.set()
        with mock.patch.object(tbench.STOPPING, "wait") as wait, \
             self.assertRaisesRegex(RuntimeError, "failed 1 times: busy"):
            tbench.retried("x", lambda: (False, "busy"), (60, 120), RuntimeError)
        wait.assert_not_called()

    def test_a_stop_during_a_retry_wait_cuts_it_short(self):
        tries = []
        with mock.patch.object(tbench.STOPPING, "wait", return_value=True) as wait, mock.patch("sys.stderr"), \
             self.assertRaisesRegex(RuntimeError, "failed 1 times, and the run is stopping: busy"):
            tbench.retried("x", lambda: tries.append(1) or (False, "busy"), (60, 120), RuntimeError)
        self.assertEqual((len(tries), [c.args[0] for c in wait.call_args_list]), (1, [60]))

    def test_a_base_queued_after_the_stop_is_not_built(self):
        with tempfile.TemporaryDirectory() as tmp:
            task = Path(tmp) / "a"
            task.mkdir()
            (task / "task.toml").write_text('[environment]\ndocker_image = "x:1"\n')
            tbench.STOPPING.set()
            with mock.patch.object(tbench, "dataset_tasks", return_value={"a": task}), \
                 mock.patch.object(tbench, "claude_versions", return_value=[]), \
                 mock.patch.object(tbench, "docker_inspect", side_effect=lambda ref, fmt: "sha" if ref == "x:1" else None), \
                 mock.patch.object(tbench.STOPPING, "wait", return_value=False), \
                 mock.patch.object(tbench.subprocess, "run") as run, mock.patch("sys.stderr"), \
                 self.assertRaisesRegex(tbench.ReadyImageError, "the run is stopping"):
                tbench.prepare_images({"dataset": {"name": "tb"}}, ["a"], {})
            run.assert_not_called()

    def test_a_stopping_run_builds_no_more_ready_images(self):
        with tempfile.TemporaryDirectory() as tmp:
            task = Path(tmp) / "a"
            task.mkdir()
            (task / "task.toml").write_text('[environment]\ndocker_image = "x:1"\n')
            builds = []

            def run(cmd, **kwargs):
                builds.append(cmd[:2])
                tbench.STOPPING.set()  # systemd's SIGTERM fails the build in flight
                return mock.Mock(returncode=1, stdout="", stderr="killed")
            with mock.patch.object(tbench, "dataset_tasks", return_value={"a": task}), \
                 mock.patch.object(tbench, "claude_versions", return_value=[]), \
                 mock.patch.object(tbench, "docker_inspect", side_effect=lambda ref, fmt: "sha" if ref == "x:1" else None), \
                 mock.patch.object(tbench, "run_docker_group", side_effect=lambda cmd, _: run(cmd)), mock.patch("sys.stderr"), \
                 self.assertRaisesRegex(tbench.ReadyImageError, "the run is stopping"):
                tbench.prepare_images({"dataset": {"name": "tb"}}, ["a"], {})
            self.assertEqual(builds, [["docker", "build"]])


@unittest.skipIf(HarborDocker is None, "needs harbor (just bench-test)")
class LeftContainersAgainstHarbor(unittest.TestCase):
    def test_harbors_project_names_start_with_the_prefix(self):
        from harbor.environments.docker.docker import _sanitize_docker_compose_project_name as sanitize
        from harbor.trial.trial import Trial
        for trial in ("Foo.Bar__X9", "_lead__a1", "break-filter-js-from-html__9VJh4qC"):
            with self.subTest(trial=trial):
                prefix = tbench.compose_prefix(trial)
                self.assertTrue(sanitize(f"{trial}__env").startswith(prefix))
                fake = mock.Mock()
                fake.config.trial_name = trial
                for key in ("tests", "k" * 40):
                    verifier = Trial._separate_verifier_session_id(fake, key)
                    self.assertTrue(sanitize(verifier).startswith(prefix), (verifier, prefix))


class ReadyPrune(unittest.TestCase):
    def test_only_images_this_job_built_go_and_none_while_another_run_is_active(self):
        before = {"sha256:old": "tbench-ready-x:1"}
        after = {"sha256:old": "tbench-ready-x:1", "sha256:new": "tbench-ready-y:1"}
        calls = []

        def run(cmd, **kwargs):
            calls.append(cmd)
            return mock.Mock(stdout="", returncode=0)
        with mock.patch.object(tbench, "docker_images", return_value=after), \
             mock.patch.object(tbench, "other_runs_active", return_value=False), \
             mock.patch.object(tbench.subprocess, "run", side_effect=run):
            tbench.prune_ready(["tbench-ready-x:1", "tbench-ready-y:1"], before)
        self.assertIn(["docker", "image", "rm", "tbench-ready-y:1"], calls)
        calls.clear()
        with mock.patch.object(tbench, "docker_images", return_value=after), \
             mock.patch.object(tbench, "other_runs_active", return_value=True), \
             mock.patch.object(tbench.subprocess, "run", side_effect=run):
            tbench.prune_ready(["tbench-ready-y:1"], before)
        self.assertEqual(calls, [])


class BuildCache(unittest.TestCase):
    def test_only_our_unshared_ready_image_steps_are_pruned(self):
        listing = (
            "ID:           ours1\nShared:       false\n"
            "Description:  mount / from exec /bin/sh -c if command -v curl; then for v in ${CLAUDE_VERSIONS}; do x; done; fi\n\n"
            "ID:           shared1\nShared:       true\n"
            "Description:  mount / from exec /bin/sh -c apt-get install -y ${PACKAGES}\n\n"
            "ID:           theirs\nShared:       false\n"
            "Description:  mount / from exec /bin/sh -c cargo build --release\n")
        calls = []

        def run(cmd, **kwargs):
            calls.append(cmd)
            return mock.Mock(stdout=listing if cmd[:3] == ["docker", "buildx", "du"] else "", returncode=0)
        with mock.patch.object(tbench.subprocess, "run", side_effect=run), \
             mock.patch.object(tbench, "run_docker_group", side_effect=lambda cmd, _: run(cmd)):
            self.assertEqual(tbench.prune_build_cache(), 1)
        self.assertEqual([c for c in calls if "prune" in c],
                         [["docker", "buildx", "prune", "-f", "--filter", "id=ours1"]])


class Parts(unittest.TestCase):
    CFG = {
        "defaults": {"model": "m", "effort": "e", "arms": ["x"], "attempts": 1, "concurrency": 2,
                     "max_retries": 0, "chunk": 2},
        "datasets": {"tb": {"name": "org/tb", "version": "sha256:1"},
                     "swe": {"name": "org/swe", "version": "sha256:2"}},
        "arms": {"x": {"agent": "bench.harbor.bruh_agent:Bruh", "kwargs": {"config": {"tools": {"mode": "script"}}}}},
        "suites": {
            "tb-only": {"dataset": "tb", "tasks": ["a", "b", "c"]},
            "mixed": {"parts": [{"suite": "tb-only"}, {"dataset": "swe", "tasks": ["d", "e"]}]},
        },
    }

    @staticmethod
    def args(suite, tasks=None):
        return argparse.Namespace(suite=suite, prune=None, arms=None, tasks=tasks)

    def test_a_suite_of_several_datasets_runs_each_in_its_own_jobs(self):
        plan = tbench.resolve(self.CFG, self.args("mixed"))
        self.assertEqual(plan["tasks"], ["a", "b", "c", "d", "e"])
        self.assertEqual([(p["dataset"]["key"], p["tasks"]) for p in plan["parts"]],
                         [("tb", ["a", "b", "c"]), ("swe", ["d", "e"])])
        self.assertEqual(plan["dataset"]["key"], "tb")
        job = tbench.job_config(plan, Path("/runs/r"), "job-03", ["d", "e"], source=plan["parts"][1]["dataset"])
        self.assertEqual(job["datasets"], [{"name": "org/swe", "version": "sha256:2", "task_names": ["org/d", "org/e"]}])
        self.assertEqual(job["agents"][0]["kwargs"]["config"], {"tools": {"mode": "script"}})

    def test_claude_subscription_jobs_mount_the_sanitized_sign_in_read_only(self):
        plan = tbench.resolve(self.CFG, self.args("tb-only"))
        self.assertNotIn("mounts", tbench.job_config(plan, Path("/runs/r"), "job-00", ["a"])["environment"])
        plan["model"] = "claude/claude-sonnet-5-6"
        mounts = tbench.job_config(plan, Path("/runs/r"), "job-00", ["a"])["environment"]["mounts"]
        self.assertEqual(mounts, [{"type": "bind", "source": str(tbench.claude_auth.CACHE_DIR),
                                   "target": "/run/bruh-claude-auth", "read_only": True}])

    def test_a_suite_can_turn_ready_images_off(self):
        plan = tbench.resolve(self.CFG, self.args("tb-only"))
        args = argparse.Namespace(no_ready=False)
        self.assertTrue(tbench.ready_wanted(plan, args))
        self.assertFalse(tbench.ready_wanted({**plan, "ready": False}, args))

    def test_the_tb41_sonnet_suite_matches_the_board(self):
        cfg = tbench.load_suites()
        plan = tbench.resolve(cfg, self.args("tb41-sonnet"))
        self.assertEqual(len(plan["tasks"]), 63)
        self.assertEqual((plan["model"], plan["effort"], plan["attempts"]), ("anthropic/claude-sonnet-5-6", "max", 5))
        job = tbench.job_config(plan, Path("/runs/r"), "job-00", plan["tasks"][:1])
        cc, bruh = job["agents"]
        self.assertEqual(cc["kwargs"], {"reasoning_effort": "max", "version": "2.1.354", "subscription": True})
        self.assertEqual(cc["env"]["CLAUDE_CODE_MAX_OUTPUT_TOKENS"], "128000")
        self.assertEqual(bruh["env"]["BRUH_PROVIDER"], "claude-subscription/default")
        self.assertEqual(job["environment"]["mounts"][0]["target"], "/run/bruh-claude-auth")

    def test_tasks_option_filters_parts(self):
        plan = tbench.resolve(self.CFG, self.args("mixed", "e,b"))
        self.assertEqual([(p["dataset"]["key"], p["tasks"]) for p in plan["parts"]], [("tb", ["b"]), ("swe", ["e"])])
        with self.assertRaises(SystemExit):
            tbench.resolve(self.CFG, self.args("mixed", "zz"))

    def test_single_dataset_suites_are_unchanged(self):
        plan = tbench.resolve(self.CFG, self.args("tb-only", "q"))
        self.assertNotIn("parts", plan)
        self.assertEqual((plan["dataset"]["key"], plan["tasks"]), ("tb", ["q"]))

    def test_the_configured_mixed_suites_resolve(self):
        cfg = tbench.load_suites()
        for suite in ("script-tune-x2", "script-holdout-x2"):
            plan = tbench.resolve(cfg, self.args(suite))
            self.assertEqual([p["dataset"]["key"] for p in plan["parts"]], ["hlb-tb21", "hlb-deepswe"])
            self.assertEqual(len(plan["parts"][1]["tasks"]), 30)
        tune = tbench.resolve(cfg, self.args("script-tune-x2"))["tasks"]
        held = tbench.resolve(cfg, self.args("script-holdout-x2"))["tasks"]
        self.assertFalse(set(tune) & set(held))


    def test_compactor_rounds_one_to_three_emit_nested_config_on_the_default_binary(self):
        cfg = tbench.load_suites()
        rounds = {
            "cmp-tune": {
                "cmp-off": None,
                "cmp-default": {},
                "cmp-chunked": {"strategy": "chunked"},
                "cmp-structured": {"strategies": {"summary": {"structured_output": True}}},
            },
            "cmp-tune2": {
                "cmp2-default": {},
                "cmp2-checkpoint": {"strategies": {"summary": {"prompt": "checkpoint"}}},
                "cmp2-tail": {"checkpoint": {"tail": {"items": 64, "bytes": 131072}}},
            },
            "cmp-tune3": {
                "cmp3-default": {},
                "cmp3-reground": {"checkpoint": {"file_ledger": {}, "reattach": {"bytes": 32768},
                                                 "transcript": {}}},
                "cmp3-mask": {"strategy": "mask"},
            },
        }
        for suite, arms in rounds.items():
            with self.subTest(suite=suite), mock.patch.object(tbench, "git_dataset", return_value=Path("/dataset")):
                plan = tbench.resolve(cfg, self.args(suite))
                job = tbench.job_config(plan, Path("/runs/r"), "job-01", plan["tasks"][:1])
                self.assertEqual({a["env"]["BENCH_ARM"]: a["kwargs"] for a in job["agents"]}, {
                    arm: {"reasoning_effort": "medium", "tool_mode": "script",
                          **({"config": {"compaction": {"trigger_tokens": 100000, **options}}}
                             if options is not None else {})}
                    for arm, options in arms.items()
                })

    def test_compactor_screen_and_followup_are_task_major_on_one_binary(self):
        cfg = tbench.load_suites()
        full = cfg["suites"]["cmp-tune"]["tasks"]
        tail = {"items": 64, "bytes": 131072}
        grounding = {"file_ledger": {}, "reattach": {"bytes": 32768, "file_bytes": 12288}, "transcript": {}}
        options = {
            "control": {},
            "tail-large": {"checkpoint": {"tail": tail}},
            "reground": {"checkpoint": grounding},
            "mask-first": {"strategy": "mask"},
            "tail-reground": {"checkpoint": {"tail": tail, **grounding}},
            "tail-reground-mask": {"strategy": "mask", "checkpoint": {"tail": tail, **grounding}},
            "checkpoint-tail": {"checkpoint": {"tail": tail}, "strategies": {"summary": {"prompt": "checkpoint"}}},
            "summary-large-tail": {"checkpoint": {"tail": tail}, "strategies": {"summary": {"chars": 24000}}},
        }
        for followup in (False, True):
            args = self.args("cmp-tune4", ",".join(full[6:]) if followup else None)
            if followup:
                args.arms = "cmp4-control,cmp4-mask-first"
            plan = tbench.resolve(cfg, args)
            expected = full[6:] if followup else full
            self.assertEqual(plan["tasks"], expected)
            self.assertEqual((plan["chunk"], plan["lanes"]), (1, 1))
            with mock.patch.object(tbench, "git_dataset", return_value=Path("/dataset")):
                job = tbench.job_config(plan, Path("/runs/r"), "job-01", expected[:1])
            self.assertEqual((job["n_attempts"], job["n_concurrent_trials"]), (1, 3))
            self.assertEqual(job["datasets"][0]["task_names"], expected[:1])
            agents = job["agents"]
            self.assertEqual(len(agents), 2 if followup else 8)
            self.assertTrue(all("binary" not in a["kwargs"] for a in agents))
            self.assertTrue(all(a["kwargs"]["reasoning_effort"] == "medium" for a in agents))
            selected = ("control", "mask-first") if followup else options
            self.assertEqual(
                {a["env"]["BENCH_ARM"]: a["kwargs"]["config"]["compaction"] for a in agents},
                {f"cmp4-{name}": {"trigger_tokens": 100000, **options[name]} for name in selected},
            )
            args.dry_run = True
            with mock.patch.dict(os.environ, {}, clear=True), \
                 mock.patch.object(tbench, "source_state", return_value={}), \
                 mock.patch.object(tbench, "binary_state", return_value=None), \
                 self.assertRaisesRegex(SystemExit, "run bench/build.sh"):
                tbench.cmd_run(args)

class Staleness(unittest.TestCase):
    @staticmethod
    def compactor_args(suite="cmp-tune4"):
        return argparse.Namespace(**vars(Parts.args(suite)), dry_run=True, allow_stale=False,
                                  label=None, note=None)

    def test_run_rejects_identical_binaries_from_different_commits(self):
        agent = "bench.harbor.bruh_agent:Bruh"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            baseline = root / "baseline"
            candidate = root / "bruh"
            for path, commit in ((baseline, "old-revision"), (candidate, "new-revision")):
                path.write_bytes(b"same binary")
                path.with_name(path.name + ".json").write_text(json.dumps({"commit": commit}))
            plan = {"model": "deepseek/fixture", "arm_specs": {
                "base": {"agent": agent, "kwargs": {"binary": "baseline"}},
                "candidate": {"agent": agent, "env": {"BRUH_BINARY": "bruh"}},
            }}
            with mock.patch.object(tbench, "ROOT", root), \
                 mock.patch.object(tbench, "BINARY", candidate), \
                 mock.patch.dict(os.environ, {"BRUH_BINARY": "not-used"}, clear=True), \
                 mock.patch.object(tbench, "resolve", return_value=plan), \
                 mock.patch.object(tbench, "load_suites"), \
                 mock.patch.object(tbench, "source_state"), \
                 mock.patch.object(tbench.shutil, "which", return_value="docker"), \
                 mock.patch.object(tbench, "credential_source", side_effect=SystemExit("passed binary preflight")):
                with mock.patch.object(sys, "argv", ["tbench", "run", "--dry-run"]), \
                     self.assertRaisesRegex(SystemExit, "base.*candidate.*same binary.*SHA-256.*measures nothing.*--allow-identical-binaries"):
                    tbench.main()
                with mock.patch.object(sys, "argv", ["tbench", "run", "--dry-run", "--allow-identical-binaries"]), \
                     self.assertRaisesRegex(SystemExit, "passed binary preflight"):
                    tbench.main()

            with mock.patch.object(tbench, "ROOT", root), mock.patch.object(tbench, "BINARY", candidate):
                candidate.with_name("bruh.json").write_text(json.dumps({"commit": "old-revision"}))
                self.assertIsNone(tbench.check_distinct_bruh_arms(plan["arm_specs"], {}))
                candidate.with_name("bruh.json").write_text(json.dumps({"commit": "new-revision"}))
                candidate.write_bytes(b"different binary")
                self.assertIsNone(tbench.check_distinct_bruh_arms(plan["arm_specs"], {}))

    def test_compactor_screen_rejects_an_existing_stale_build(self):
        now = self.state("same", dirty=True)
        built = {**now, "diff_sha256": "older-diff", "sha256": "old-build", "extras": "plugins"}
        with mock.patch.dict(os.environ, {}, clear=True), \
             mock.patch.object(tbench, "source_state", return_value=now), \
             mock.patch.object(tbench, "binary_state", return_value=built), \
             mock.patch.object(tbench.subprocess, "run") as run, \
             self.assertRaisesRegex(SystemExit, "was built from.*checkout.*Rebuild"):
            tbench.cmd_run(self.compactor_args())
        run.assert_not_called()

    def test_default_subscription_arms_require_an_extras_build(self):
        now = self.state("same")
        built = {**now, "sha256": "public-build", "extras": ""}
        with mock.patch.dict(os.environ, {}, clear=True), \
             mock.patch.object(tbench, "source_state", return_value=now), \
             mock.patch.object(tbench, "binary_state", return_value=built) as binary_state, \
             mock.patch.object(tbench, "git_dataset", return_value=Path("/dataset")), \
             mock.patch.object(tbench.subprocess, "run", return_value=mock.Mock(stdout="mock")), \
             mock.patch("builtins.print"):
            for suite in ("cmp-tune", "cmp-tune2", "cmp-tune3", "cmp-tune4"):
                with self.subTest(suite=suite), self.assertRaisesRegex(SystemExit, "claude-subscription.*BRUH_BUILD_EXTRAS"):
                    tbench.cmd_run(self.compactor_args(suite))
            binary_state.return_value = {**built, "extras": "plugins"}
            self.assertEqual(tbench.cmd_run(self.compactor_args()), 0)
            binary_state.reset_mock()
            with mock.patch.dict(os.environ, {"BRUH_BINARY": "explicit-binary"}):
                self.assertEqual(tbench.cmd_run(self.compactor_args()), 0)
            cfg = tbench.load_suites()
            cfg["arms"]["cmp4-control"]["kwargs"]["binary"] = "historical-pin"
            args = self.compactor_args()
            args.arms = "cmp4-control"
            with mock.patch.object(tbench, "load_suites", return_value=cfg):
                self.assertEqual(tbench.cmd_run(args), 0)
            binary_state.assert_not_called()

    def test_public_default_build_can_run_with_an_arm_local_subscription_binary(self):
        cfg = tbench.load_suites()
        cfg["arms"]["cmp4-control"]["env"]["BRUH_PROVIDER"] = "anthropic/default"
        override = cfg["arms"]["cmp4-mask-first"]["env"]
        override["BRUH_BINARY"] = "subscription-binary"
        args = self.compactor_args()
        args.arms = "cmp4-control,cmp4-mask-first"
        now = self.state("same")
        with mock.patch.dict(os.environ, {}, clear=True), \
             mock.patch.object(tbench, "load_suites", return_value=cfg), \
             mock.patch.object(tbench, "source_state", return_value=now), \
             mock.patch.object(tbench, "binary_state", return_value={**now, "extras": ""}), \
             mock.patch.object(tbench, "git_dataset", return_value=Path("/dataset")), \
             mock.patch.object(tbench.subprocess, "run", return_value=mock.Mock(stdout="mock")), \
             mock.patch("builtins.print"):
            self.assertEqual(tbench.cmd_run(args), 0)
            del override["BRUH_BINARY"]
            with self.assertRaisesRegex(SystemExit, "claude-subscription.*BRUH_BUILD_EXTRAS"):
                tbench.cmd_run(args)

    def test_digest_reports_a_binary_that_disappears_after_stat(self):
        path = mock.Mock(spec=Path)
        path.is_file.return_value = True
        for error in (FileNotFoundError, IsADirectoryError):
            with self.subTest(error=error):
                path.open.side_effect = error
                self.assertIsNone(tbench.binary_digest(path))

    def test_binary_paths_leave_bench_out(self):
        self.assertEqual(tbench.BINARY_PATHS, (".", ":!bench"))

    @staticmethod
    def state(commit: str, dirty: bool = False) -> dict:
        return {"commit": commit, "dirty": dirty, "diff_sha256": "d" if dirty else None}

    def test_a_clean_build_of_an_earlier_commit_with_only_bench_changes_is_current(self):
        self.assertEqual(tbench.binary_staleness(self.state("a"), self.state("b"), same_source=True), "ok")

    def test_a_build_of_other_compiled_source_is_stale(self):
        self.assertEqual(tbench.binary_staleness(self.state("a"), self.state("b"), same_source=False), "stale")
        self.assertEqual(tbench.binary_staleness(self.state("a", dirty=True), self.state("b"), same_source=True), "stale")

    def test_a_clean_build_of_head_under_uncommitted_changes_is_noted(self):
        self.assertEqual(tbench.binary_staleness(self.state("a"), self.state("a", dirty=True), same_source=True), "note")
        self.assertEqual(tbench.binary_staleness(self.state("a"), self.state("a"), same_source=True), "ok")


if __name__ == "__main__":
    unittest.main()
