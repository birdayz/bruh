"""Offline harness checks; no model credentials, subprocess providers or network."""
import contextlib
import io
import json
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import patch

import data
import friction
import run


class HarnessTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.state = self.root / "state.jsonl"

    def save_writes(self, rows):
        self.state.write_text("".join(json.dumps(r) + "\n" for r in rows))

    def test_readonly_rejects_writes(self):
        answers = {
            "email": data.truth_email(),
            "overdue_total": str(data.truth_overdue_enterprise_berlin_eur()),
            "refunds": str(data.truth_refunds_september()),
            "phones": " ".join([*sum(data.truth_phones()[0].values(), []), "12", "99"]),
        }
        for scenario, answer in answers.items():
            with self.subTest(scenario=scenario):
                self.state.unlink(missing_ok=True)
                self.assertTrue(run.grade_run(answer, self.state, scenario, 0, False)[0])
                self.save_writes([{"action": "message", "channel": "ops", "text": "oops"}])
                self.assertFalse(run.grade_run(answer, self.state, scenario, 0, False)[0])

    def test_failure_or_timeout_cannot_pass(self):
        self.assertFalse(run.grade_run(data.truth_email(), self.state, "email", 1, False)[0])
        self.assertFalse(run.grade_run(data.truth_email(), self.state, "email", None, True)[0])

    def test_exact_deploy_and_no_extra_writes(self):
        post = {"action": "message", "channel": "ops", "text": "Deploy finished"}
        self.save_writes([post])
        self.assertTrue(run.grade_deploy("", self.state)[0])
        self.save_writes([{**post, "text": "Not deploy finished"}])
        self.assertFalse(run.grade_deploy("", self.state)[0])
        self.save_writes([post, post])
        self.assertFalse(run.grade_deploy("", self.state)[0])

    def test_exact_escalations(self):
        expected = data.truth_escalations()
        rows = [{"action": "comment", "ticket_id": t, "text": f"Escalated to {m}"} for t, m in expected.items()]
        rows.append({"action": "message", "channel": "support", "text": ", ".join(map(str, expected))})
        self.save_writes(rows)
        self.assertTrue(run.grade_escalations("", self.state)[0])
        rows[0]["text"] = "Do not escalate to " + next(iter(expected.values()))
        self.save_writes(rows)
        self.assertFalse(run.grade_escalations("", self.state)[0])

    def test_report_keeps_failed_attempts_but_excludes_incomplete_metrics(self):
        row = {"model": "model", "effort": None, "mode": "script", "scenario": "email",
               "category": "simple", "rep": 1, "ok": True, "exit": 0, "timed_out": False,
               "steps": 2, "input_tokens": 100, "fresh_input_tokens": 50, "output_tokens": 10,
               "wall_s": 2, "direct_calls": 1, "nested_calls": 1, "detail": {}, "answer": "ok"}
        failed = {**row, "rep": 2, "ok": False, "exit": 1, "outcome": "startup_failure",
                  "steps": 0, "input_tokens": 0, "stderr_excerpt": "429 quota exceeded"}
        (self.root / "results.jsonl").write_text(json.dumps(row) + "\n" + json.dumps(failed) + "\n")
        report = subprocess.run([sys.executable, str(run.HERE / "report.py"), str(self.root)],
                                capture_output=True, text=True, check=True).stdout
        self.assertIn("1/2 passed · 1/2 completed · mean 2.0 steps", report)
        self.assertIn("startup_failure", report)
        self.assertIn("429 quota exceeded", report)

    def test_effort_identity(self):
        self.assertNotEqual(run.run_name("model", "high", "direct", "email", 1),
                            run.run_name("model", "low", "direct", "email", 1))
        self.assertNotEqual(run.run_key("model", "high", "direct", "email", 1),
                            run.run_key("model", None, "direct", "email", 1))
        self.assertEqual(run.run_name("model", None, "direct", "email", 1), "model-direct-email-1")

    def test_manifest_guards_and_legacy_refusal(self):
        binary = self.root / "bruh"
        binary.write_bytes(b"first binary")
        args = ([('model', 'high')], ['direct', 'script'], ['email'], 60, 1)
        out = self.root / "out"
        out.mkdir()
        with patch.object(run, "BRUH", str(binary)):
            first = run.ensure_manifest(out, *args)
            self.assertEqual(first["provider"], {"type": "anthropic", "name": "default"})
            self.assertEqual(first, run.ensure_manifest(out, *args))
            manifest = out / "manifest.json"
            manifest.write_text(json.dumps({**first, "provider": {"type": "anthropic", "name": "other"}}))
            with self.assertRaises(ValueError):
                run.ensure_manifest(out, *args)
            manifest.write_text(json.dumps(first))
            with self.assertRaises(ValueError):
                run.ensure_manifest(out, [('model', 'low')], *args[1:])
            binary.write_bytes(b"second binary")
            with self.assertRaises(ValueError):
                run.ensure_manifest(out, *args)
            binary.write_bytes(b"first binary")
            with patch.object(run, "HERE", self.root):
                for name in first["files_sha256"]:
                    (self.root / name).write_text("changed harness")
                with self.assertRaises(ValueError):
                    run.ensure_manifest(out, *args)
            legacy = self.root / "legacy"
            legacy.mkdir()
            (legacy / "results.jsonl").touch()
            with self.assertRaises(ValueError):
                run.ensure_manifest(legacy, *args)

    def test_directory_lock(self):
        with run.acquire_lock(self.root):
            with self.assertRaises(ValueError):
                run.acquire_lock(self.root)
        run.acquire_lock(self.root).close()

    def test_invalid_arguments_fail_before_model_calls(self):
        for args in (["--modes", "typo"], ["--scenarios", "missing"], ["--reps", "0"],
                     ["--workers", "-1"], ["--timeout", "0"], ["--models", "model:"],
                     ["--models", "model,model"], ["--modes", "script,script"]):
            with self.subTest(args=args), patch.object(sys, "argv", ["run.py", *args]), contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as e:
                    run.main()
                self.assertEqual(e.exception.code, 2)

    def test_harness_exception_nonzero(self):
        binary = self.root / "bruh"
        binary.write_bytes(b"fake")
        with patch.object(run, "BRUH", str(binary)), patch.object(run, "run_one", side_effect=RuntimeError("offline failure")), \
             patch.object(sys, "argv", ["run.py", "--out", str(self.root / "out"), "--models", "model", "--modes", "script", "--scenarios", "email", "--reps", "1"]), \
             contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(run.main(), 1)

    def test_startup_failure_stops_admission_and_records_inflight(self):
        binary = self.root / "bruh"
        binary.write_bytes(b"fake")
        out = self.root / "out"
        barrier = threading.Barrier(2)

        def fake_run(out, model, effort, mode, scenario, rep, timeout, launch):
            barrier.wait(timeout=5)
            return {"model": model, "effort": effort, "mode": mode, "scenario": scenario, "rep": rep,
                    "ok": False, "outcome": "startup_failure", "steps": 0, "exit": 1, "timed_out": False,
                    "stderr_excerpt": "429 quota exceeded", "input_tokens": 0, "output_tokens": 0, "wall_s": 0}

        stderr = io.StringIO()
        with patch.object(run, "BRUH", str(binary)), patch.object(run, "run_one", side_effect=fake_run) as call, \
             patch.object(sys, "argv", ["run.py", "--out", str(out), "--models", "model", "--workers", "2", "--reps", "3"]), \
             contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(stderr):
            self.assertEqual(run.main(), 1)
        self.assertEqual(call.call_count, 2)
        rows = [json.loads(line) for line in (out / "results.jsonl").read_text().splitlines()]
        self.assertEqual(len(rows), 2)
        self.assertTrue(all(r["outcome"] == "startup_failure" for r in rows))
        self.assertIn("429 quota exceeded", stderr.getvalue())

    def test_run_one_passes_only_the_selected_credential(self):
        parent = {"PATH": "/usr/bin", "ANTHROPIC_API_KEY": "selected-key", "OPENAI_API_KEY": "canary-other",
                  "GH_TOKEN": "canary-token", "CANARY_SECRET": "canary-secret"}
        proc = subprocess.CompletedProcess([], 0, "", "")
        with patch.object(run.subprocess, "run", return_value=proc) as launch, \
                patch.dict(run.os.environ, parent, clear=True), \
                patch.object(run, "PROVIDER", {"type": "anthropic", "name": "default"}):
            run.run_one(self.root, "model", None, "script", "email", 1, 30)
        env = launch.call_args.kwargs["env"]
        self.assertEqual(env["ANTHROPIC_API_KEY"], "selected-key")
        self.assertEqual(env["PATH"], "/usr/bin")
        self.assertNotIn("canary", json.dumps(env))

    def test_custom_launch_keeps_fixture_mcp_tools_and_records_only_credential_names(self):
        binary = self.root / "custom-bruh"
        binary.write_bytes(b"not executed")
        settings = self.root / "fixture.json"
        settings.write_text('{"route":"fixture-only"}')
        out = self.root / "out"
        args = ["run.py", "--binary", str(binary), "--out", str(out), "--provider", "Custom_2/work",
                "--provider-env", "FIXTURE_SECRET", "--provider-settings", str(settings),
                "--models", "model", "--scenarios", "email", "--modes", "script", "--reps", "1"]
        with patch.object(run.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, "", "")) as process, \
                patch.dict(run.os.environ, {"FIXTURE_SECRET": "key", "OPENAI_API_KEY": "canary"}), \
                patch.object(sys, "argv", args), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(run.main(), 0)
        command = process.call_args.args[0]
        self.assertEqual(command[0], str(binary))
        self.assertEqual(command[command.index("--provider") + 1], "Custom_2/work")
        env = process.call_args.kwargs["env"]
        self.assertEqual(env["FIXTURE_SECRET"], "key")
        self.assertNotIn("OPENAI_API_KEY", env)
        config = json.loads((Path(env["HOME"]) / ".bruh/config.yaml").read_text())
        self.assertEqual(config["providers"], {"Custom_2": {"work": {"route": "fixture-only"}}})
        self.assertEqual(set(config["mcp"]), set(run.SERVERS))
        manifest = json.loads((out / "manifest.json").read_text())
        self.assertEqual(manifest["provider_env"], ["FIXTURE_SECRET"])
        self.assertEqual(manifest["provider"], {"type": "Custom_2", "name": "work"})
        self.assertNotIn("route", manifest)

    def test_run_one_preserves_infrastructure_reason(self):
        proc = subprocess.CompletedProcess([], 1, "", "429 quota exceeded")
        with patch.object(run.subprocess, "run", return_value=proc) as launch:
            row = run.run_one(self.root, "model", None, "script", "email", 1, 30)
        command = launch.call_args.args[0]
        self.assertEqual(command[command.index("--provider") + 1], "anthropic/default")
        self.assertEqual(row["provider"], {"type": "anthropic", "name": "default"})
        self.assertEqual(row["outcome"], "startup_failure")
        self.assertFalse(row["ok"])
        self.assertEqual(row["stderr_excerpt"], "429 quota exceeded")
        self.assertEqual((self.root / "runs/model-script-email-1/stderr.txt").read_text(), "429 quota exceeded")

    def test_timeouts_remain_distinct(self):
        error = subprocess.TimeoutExpired([], 30, output=b"partial", stderr=b"timeout diagnostics")
        with patch.object(run.subprocess, "run", side_effect=error):
            row = run.run_one(self.root, "model", None, "script", "email", 1, 30)
        self.assertEqual(row["outcome"], "timeout")
        self.assertTrue(row["timed_out"])
        self.assertFalse(row["ok"])
        self.assertEqual(row["stderr_excerpt"], "timeout diagnostics")
        self.assertEqual(run.outcome(False, 1, 1, False), "execution_failure")
        self.assertEqual(run.outcome(False, 1, 0, False), "behavioral_failure")

    def test_legacy_regrade(self):
        root = self.root / "runs/model-script-email-1"
        root.mkdir(parents=True)
        (root / "session.jsonl").write_text(json.dumps({"kind": "item", "data": {
            "type": "message", "role": "assistant", "text": data.truth_email()}}) + "\n")
        row = {"model": "model", "effort": "high", "mode": "script", "scenario": "email", "rep": 1,
               "exit": 0, "timed_out": False}
        self.assertTrue(run.regrade_result(self.root, row)["ok"])

    def test_friction_categories(self):
        for text, expected in [
            ("more than 16 host calls outstanding", "host concurrency limit"),
            ("value is not iterable", "value shape assumption"),
            ("Result must be finite, acyclic JSON data", "non-JSON result"),
            ("customer 12 is archived; archived customers cannot be read", "tool error (expected)"),
            ("unknown channel #wrong", "other"),
        ]:
            self.assertEqual(friction.classify(json.dumps({"error": text}))[0], expected)

    def test_fake_mcp_invalid_arguments_do_not_crash(self):
        messages = [
            {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
                "name": "get_customer", "arguments": {"customer_id": "not an integer"}}},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "get_customer", "arguments": {"customer_id": 1}}},
        ]
        proc = subprocess.run([sys.executable, str(run.HERE / "fake_mcp.py"), "crm", str(self.state)],
                              input="".join(json.dumps(m) + "\n" for m in messages), text=True, capture_output=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        rows = [json.loads(line) for line in proc.stdout.splitlines()]
        self.assertTrue(rows[0]["result"]["isError"])
        self.assertEqual(rows[1]["result"]["structuredContent"]["id"], 1)
        self.assertFalse(self.state.exists())


if __name__ == "__main__":
    unittest.main()
