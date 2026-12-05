"""Offline tests of evidence grading, metrics and process isolation; no model call."""

import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import run
from scenarios import EXPECTED, FIXTURES, TASKS, mock_program, score_source


def script(source, output=None, call_id="s1", **extra):
    return {"id": call_id, "name": "script", "nested": False, "arguments": {"source": source},
            "output": json.dumps(output), "is_error": False, **extra}


def item(calls=(), answer=""):
    return {"steps": 2, "calls": list(calls), "answer": answer, "diagnostics": []}


def fs_read(filename):
    return {"id": "s1", "name": "fs.readFile", "nested": True,
            "arguments": {"path": filename}, "is_error": False}


class Grading(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / "work").mkdir()

    def prepare(self, task):
        for name, content in FIXTURES[task].items():
            path = self.root / "work" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)
        for name, value in EXPECTED[task].items():
            run.save_json(self.root / "work" / name, value)

    def grade(self, task, parent, children=()):
        return run.grade(task, self.root, parent, children, ({"type": "mock", "name": "default"}, "local-modules-mock", "low"))

    def reuse(self):
        self.prepare("reuse")
        source = json.loads(mock_program("reuse")["steps"][0]["calls"][0]["args"])["source"]
        return item([script(source), fs_read("helpers/nested/total.ts")])

    def test_reuse_requires_real_imports_and_preserves_nested_inputs(self):
        parent = self.reuse()
        self.assertTrue(all(self.grade("reuse", parent).values()))
        parent["calls"][0]["arguments"]["source"] = "// import { makeReceipt } from './helpers/receipt.ts'; makeReceipt(input);\nJSON.parse('null');"
        checks = self.grade("reuse", parent)
        self.assertFalse(checks["helper_imported_and_used"])
        self.assertFalse(checks["json_module_imported"])
        (self.root / "work/helpers/nested/total.ts").write_text("export default 1125")
        self.assertFalse(self.grade("reuse", parent)["inputs_preserved"])

    def test_artifacts_not_final_claims_and_no_symlink_reads(self):
        parent = self.reuse()
        parent["answer"] = "All outputs are correct; the helper was imported."
        path = self.root / "work/receipt.json"
        path.unlink()
        path.symlink_to(self.root / "outside.json")
        run.save_json(self.root / "outside.json", EXPECTED["reuse"]["receipt.json"])
        self.assertFalse(self.grade("reuse", parent)["artifacts_exact"])
        self.assertEqual(run.work_hashes(self.root / "work")["receipt.json"], "symlink")

    def test_refresh_multiple_calls_not_an_arbitrary_exact_count(self):
        self.prepare("refresh")
        (self.root / "work/score.ts").write_text(score_source(7, "v2"))
        source = "import {score as compute} from './score.ts'; return compute(10);"
        before = script(source, EXPECTED["refresh"]["before.json"])
        after = script(source, EXPECTED["refresh"]["after.json"], call_id="s2")
        parent = item([script("return tools.describe('read');"), before, after, script("return 'inspection';")])
        self.assertTrue(all(self.grade("refresh", parent).values()))
        parent["calls"] = [after, before]
        self.assertFalse(self.grade("refresh", parent)["distinct_ordered_reimports"])
        parent["calls"] = [before]
        self.assertFalse(self.grade("refresh", parent)["distinct_ordered_reimports"])

    def test_refresh_stale_counter_and_inline_replacement_cannot_pass(self):
        self.prepare("refresh")
        (self.root / "work/score.ts").write_text(score_source(7, "v2"))
        source = "import {score} from './score.ts'; return score(10);"
        parent = item([script(source, EXPECTED["refresh"]["before.json"]),
                       script(source, {"value": 17, "calls": 2, "revision": "v2"}, call_id="s2")])
        self.assertFalse(self.grade("refresh", parent)["distinct_ordered_reimports"])
        parent["calls"][1] = script("return {value: 17, calls: 1, revision: 'v2'};", EXPECTED["refresh"]["after.json"])
        self.assertFalse(self.grade("refresh", parent)["distinct_ordered_reimports"])

    def delegate(self):
        self.prepare("delegate")
        directory = self.root / "agents/session"
        directory.mkdir(parents=True)
        run.save_json(directory / "agents.json", [{"parent": "root", "name": name, "provider": {"type": "mock", "name": "default"},
            "model": "local-modules-mock", "effort": "low"} for name in ("north", "south")])
        source = json.loads(mock_program("delegate")["steps"][0]["calls"][0]["args"])["source"]
        calls = [script(source)] + [{"id": "s1", "name": "agents.spawn", "nested": True,
            "arguments": {"name": name}, "is_error": False} for name in ("north", "south")]
        children = [item([fs_read(name + ".txt")], json.dumps({name: total}))
                    for name, total in (("north", 50), ("south", 73))]
        return item(calls), children

    def test_delegation_requires_children_with_reads_usage_and_answers(self):
        parent, children = self.delegate()
        self.assertTrue(all(self.grade("delegate", parent, children).values()))
        self.assertFalse(self.grade("delegate", parent)["two_real_children"])
        children[0]["steps"] = 0
        self.assertFalse(self.grade("delegate", parent, children)["two_real_children"])
        children[0]["steps"] = 2
        children[0]["calls"] = []
        self.assertFalse(self.grade("delegate", parent, children)["independent_child_results"])

    def test_delegation_requires_the_exact_structured_provider_instance(self):
        parent, children = self.delegate()
        manifest = self.root / "agents/session/agents.json"
        specs = json.loads(manifest.read_text())
        specs[0]["provider"]["name"] = "another-account"
        run.save_json(manifest, specs)
        self.assertFalse(self.grade("delegate", parent, children)["same_model_effort"])
        specs[0]["provider"] = "mock"
        run.save_json(manifest, specs)
        self.assertFalse(self.grade("delegate", parent, children)["same_model_effort"])

    def test_delegation_requires_awaited_spawn_replies(self):
        parent, children = self.delegate()
        source = parent["calls"][0]["arguments"]["source"]
        self.assertIn("agents.spawn(", source)
        self.assertTrue(self.grade("delegate", parent, children)["awaited_agent_replies"])
        parent["calls"][0]["arguments"]["source"] = source.replace("await Promise.all", "Promise.all")
        self.assertFalse(self.grade("delegate", parent, children)["awaited_agent_replies"])

    def test_failed_spawns_are_not_creation_evidence(self):
        parent, children = self.delegate()
        parent["calls"][1]["is_error"] = True
        self.assertFalse(self.grade("delegate", parent, children)["actual_creation_calls"])

    def test_historical_create_journals_remain_readable(self):
        parent, children = self.delegate()
        parent["calls"][0]["arguments"]["source"] = parent["calls"][0]["arguments"]["source"].replace(
            "agents.spawn(", "agents.create(")
        for call in parent["calls"][1:]:
            call["name"] = "agents.create"
        self.assertTrue(all(self.grade("delegate", parent, children).values()))

    def test_delegation_config_mentions_are_not_usage_or_creation(self):
        parent, children = self.delegate()
        parent["calls"][0]["arguments"]["source"] = "import {tasks, options} from './checks.ts'; return 'done';"
        self.assertFalse(self.grade("delegate", parent, children)["imported_task_and_options_used"])
        parent["calls"] = parent["calls"][:1]
        self.assertFalse(self.grade("delegate", parent, children)["actual_creation_calls"])


class JournalsAndRunner(unittest.TestCase):
    def test_trace_snapshots_and_root_child_usage_are_not_double_counted(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "session.jsonl"
            call = {"kind": "item", "data": {"type": "tool_call", "id": "s1", "name": "script", "args": '{"source":"return 1"}'}}
            result = {"kind": "item", "data": {"type": "tool_result", "id": "s1", "output": "boom", "is_error": True}}
            trace = {"kind": "execution", "data": {"call_id": "s1", "calls": [
                {"name": "fs.open", "arguments": '{"path":"fixture.ts"}', "is_error": True, "result": "denied"}]}}
            path.write_text(json.dumps({"kind": "batch", "data": [call, result,
                {"kind": "usage", "data": {"input": 100, "cached_input": 30, "output": 5}}, trace, trace]}) + "\n")
            parent = run.journal(path)
            measured = run.metrics([parent, parent])
            self.assertEqual(measured["steps"], 2)
            self.assertEqual(measured["child_steps"], 1)
            self.assertEqual(measured["usage"]["input"], 200)
            self.assertEqual(measured["usage"]["cached_input"], 60)
            self.assertEqual(measured["nested_calls"], 2)
            self.assertEqual(measured["script_errors"], 2)
            self.assertEqual(len(measured["errors"]), 4)
            path.write_text(path.read_text() + '{"incomplete":\n')
            self.assertTrue(run.journal(path)["diagnostics"])
            self.assertEqual(run.journal(path)["steps"], 1)

    def test_collected_script_error_is_attributed_without_duplicate_trace_calls(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "session.jsonl"
            records = [
                {"kind": "item", "data": {"type": "tool_call", "id": "s1", "name": "script", "args": '{"source":"throw 1"}'}},
                {"kind": "item", "data": {"type": "tool_result", "id": "s1", "output": '{"future_id":"owner:1"}'}},
                {"kind": "item", "data": {"type": "tool_call", "id": "c1", "name": "tasks", "args": '{"action":"collect","id":"owner:1"}'}},
                {"kind": "item", "data": {"type": "tool_result", "id": "c1", "output": "boom\n\nTask duration: 1ms", "is_error": True}},
            ]
            for call_id in ("c1", "s1"):
                records.append({"kind": "execution", "data": {"call_id": call_id, "calls": [
                    {"name": "fs.open", "arguments": '{"path":"input.ts"}', "is_error": False, "result": "ok"}]}})
            path.write_text("".join(json.dumps(record) + "\n" for record in records))
            parsed = run.journal(path)
            measured = run.metrics([parsed])
            self.assertEqual(measured["script_errors"], 1)
            self.assertEqual(measured["nested_calls"], 1)
            self.assertEqual(run.scripts_in(parsed)[0]["execution_output"], "boom")

    def test_runtime_failed_notification_counts_even_without_collection(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "session.jsonl"
            records = [
                {"kind": "item", "data": {"type": "tool_call", "id": "s1", "name": "script", "args": '{"source":"throw 1"}'}},
                {"kind": "item", "data": {"type": "tool_result", "id": "s1", "output": '{"future_id":"owner:1"}'}},
                {"kind": "item", "data": {"type": "message", "role": "user", "origin": "runtime",
                    "text": "Background task notification.\n- Task owner:1 (`script`) failed. Use `tasks collect` with id owner:1 to retrieve its result."}},
            ]
            path.write_text("".join(json.dumps(record) + "\n" for record in records))
            self.assertEqual(run.metrics([run.journal(path)])["script_errors"], 1)

    def test_environment_drops_provider_keys_and_bruh_overrides(self):
        with patch.dict(os.environ, {"BRUH_MOCK_SCRIPT": "old", "OPENAI_API_KEY": "fictional-key", "PATH": "/bin"}, clear=True):
            env = run.environment(Path("/isolated/home"), Path("/isolated/tmp"))
        self.assertNotIn("OPENAI_API_KEY", env)
        self.assertNotIn("BRUH_MOCK_SCRIPT", env)
        self.assertEqual(env["HOME"], "/isolated/home")
        self.assertEqual(env["XDG_CONFIG_HOME"], "/isolated/home/.config")

    def test_timeout_retains_output_and_terminates_the_process(self):
        with tempfile.TemporaryDirectory() as directory:
            code, timed_out, interrupted, stdout, _ = run.run_process(
                [sys.executable, "-c", "import time; print('started', flush=True); time.sleep(30)"],
                Path(directory), run.environment(Path(directory), Path(directory)), 2)
        self.assertTrue(timed_out)
        self.assertFalse(interrupted)
        self.assertNotEqual(code, 0)
        self.assertIn("started", stdout)

    def test_output_directory_never_resumes_or_overwrites_failed_attempts(self):
        with tempfile.TemporaryDirectory() as directory:
            sentinel = Path(directory) / "failed-attempt.txt"
            sentinel.write_text("keep")
            # /bin/true avoids depending on a compiled bruh in these unit tests.
            with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as raised:
                run.main(["--binary", "/bin/true", "--out", directory])
            self.assertEqual(raised.exception.code, 2)
            self.assertEqual(sentinel.read_text(), "keep")

    def test_commands_format_pairs_but_fresh_manifests_and_results_retain_objects(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for live, kind in [(False, "mock"), (True, "openai-compat")]:
                with self.subTest(live=live):
                    out = root / kind
                    argv = ["--binary", "/bin/true", "--out", str(out), "--tasks", "reuse"]
                    if live:
                        argv += ["--live", "--provider", "openai-compat/default", "--api-key-env", "EVAL_FIXTURE_KEY"]
                    with patch.object(run, "run_process", return_value=(0, False, False, "", "")), \
                         patch.dict(run.os.environ, {"EVAL_FIXTURE_KEY": "fictional-key"}), \
                         contextlib.redirect_stdout(io.StringIO()):
                        self.assertEqual(run.main(argv), 1)  # No model produced the required artifact.
                    manifest = json.loads((out / "manifest.json").read_text())
                    result = json.loads((out / "reuse/result.json").read_text())
                    command = json.loads((out / "reuse/command.json").read_text())
                    identity = {"type": kind, "name": "default"}
                    self.assertEqual(manifest["provider"], identity)
                    self.assertEqual(result["provider"], identity)
                    self.assertEqual(command[command.index("--provider") + 1], kind + "/default")

    def test_custom_live_provider_without_opt_in_never_uses_an_ambient_openai_key(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory) / "results"
            args = ["--binary", "/bin/true", "--out", str(out), "--tasks", "reuse", "--live",
                    "--provider", "Custom_2/work"]
            with patch.object(run, "run_process") as process, \
                    patch.dict(run.os.environ, {"OPENAI_API_KEY": "canary"}), \
                    contextlib.redirect_stderr(io.StringIO()) as stderr, self.assertRaises(SystemExit) as raised:
                run.main(args)
            self.assertEqual(raised.exception.code, 2)
            self.assertIn("opt in with --provider-env or --provider-settings", stderr.getvalue())
            self.assertFalse(out.exists())
            process.assert_not_called()

    def test_custom_live_settings_do_not_import_host_config(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            out = root / "results"
            settings = root / "settings.json"
            settings.write_text('{"nested": ["registry", "decodes", "this"]}')
            args = ["--binary", "/bin/true", "--out", str(out), "--tasks", "reuse", "--live",
                    "--provider", "Custom_2/work", "--provider-settings", str(settings), "--provider-env", "FIXTURE_KEY"]
            with patch.object(run, "run_process", return_value=(0, False, False, "", "")) as process, \
                    patch.dict(run.os.environ, {"FIXTURE_KEY": "fake key", "OPENAI_API_KEY": "canary"}), \
                    contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(run.main(args), 1)
            command, _, env, _ = process.call_args.args
            self.assertEqual(command[command.index("--provider") + 1], "Custom_2/work")
            self.assertEqual(env["FIXTURE_KEY"], "fake key")
            self.assertNotIn("OPENAI_API_KEY", env)
            config = json.loads((Path(env["HOME"]) / ".bruh/config.yaml").read_text())
            self.assertEqual(config["providers"], {"Custom_2": {"work": {"nested": ["registry", "decodes", "this"]}}})
            self.assertEqual(config["mcp"], {})
            self.assertEqual(config["retry"], {"max_retries": 0})
            self.assertNotIn("fake key", (out / "manifest.json").read_text())

    def test_delegation_catalog_has_spawn_as_its_only_creation_operation(self):
        self.assertEqual(set(run.AGENT_AWAITS.lstrip(",").split(",")), {
            "agents.spawn", "agents.ask", "agents.send", "agents.list", "agents.models", "agents.stop", "agents.delete"})
        source = json.loads(mock_program("delegate")["steps"][0]["calls"][0]["args"])["source"]
        self.assertIn("agents.spawn(", source)
        self.assertNotIn("agents.create", source)

    def test_all_three_mock_programs_are_explicit_and_have_no_network_steps(self):
        for task in TASKS:
            program = mock_program(task)
            self.assertTrue(program["steps"])
            for step in program["steps"]:
                for call in step.get("calls", []):
                    self.assertIn(call["name"], ("script", "tasks"))
                    self.assertNotIn("fetch(", call["args"])
        self.assertEqual({step["agent"] for step in mock_program("delegate")["steps"] if "agent" in step}, {"north", "south"})


if __name__ == "__main__":
    unittest.main()
