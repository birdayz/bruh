"""Offline provider-selection contracts for the benchmark launch boundaries.

Run from the repository root:

    uv run --offline --no-project --with harbor==0.27.0 python -m unittest bench.test_providers

Harbor and OSWorld use temporary local guest filesystems. If a current bruh binary
is available, readiness probes use it with EOF and disposable credentials, never
making a model request. Set BRUH_TEST_BINARY to select that binary explicitly.
"""

import asyncio
import contextlib
import importlib.util
import io
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path, PurePosixPath
from unittest import mock

from bench.provider import (
    PROVIDER_CONFIG_READY,
    guest_provider_config_command,
    parse_provider,
    provider_selector,
)

HERE = Path(__file__).resolve().parent
BRUH_BINARY = Path(os.environ.get("BRUH_TEST_BINARY", HERE.parent / "target/debug/bruh")).expanduser().resolve()
def load(name, path):
    spec = importlib.util.spec_from_file_location(name, HERE / path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


browser = load("bench_browser_run", "browser/run.py")
osworld = load("bench_osworld_run", "osworld/run.py")


try:
    # The real Harbor, from uv's cache: its agent API is pydantic models and
    # decorators, and a stub of it tests the stub. Without it, the Harbor
    # cases skip and the rest still run.
    from bench.harbor import bruh_agent as harbor
except ImportError:
    harbor = None

HARBOR_SKIP = "needs Harbor: uv run --offline --no-project --with harbor==0.27.0 python -m unittest bench.test_providers"


def guest_shell(home, command):
    """Execute only the local file/probe commands against a temporary guest HOME."""
    done = subprocess.run(
        ["bash", "-c", command], capture_output=True, text=True,
        env={**os.environ, "HOME": str(home)}, check=True,
    )
    return done.stdout


class ProviderIdentity(unittest.TestCase):
    def test_exact_pair_round_trips_as_structured_metadata(self):
        for selector in ("openai-compat/default", "openai-compat/work", "Kind-1/Account_2"):
            with self.subTest(selector=selector):
                provider = parse_provider(selector)
                kind, name = selector.split("/")
                self.assertEqual(provider, {"type": kind, "name": name})
                self.assertEqual(json.loads(json.dumps(provider)), provider)
                self.assertEqual(provider_selector(provider), selector)
        self.assertNotEqual(parse_provider("openai-compat/default"), parse_provider("openai-compat/work"))

    def test_rejects_unqualified_or_malformed_selectors(self):
        for selector in (
            "", "openai-compat", "openai-compat/", "/work", "/", "openai-compat/work/other",
            "openai-compat/work.name", "openai-compat/with space", "openai-compat/é", "openai-compat/line\n",
        ):
            with self.subTest(selector=selector), self.assertRaisesRegex(ValueError, "type/name"):
                parse_provider(selector)

    def test_benchmark_flags_reject_old_kind_only_input(self):
        for module in (browser, osworld):
            with self.subTest(module=module.__name__), contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as raised:
                    module.parse_args(["-p", "openai-compat"])
                self.assertEqual(raised.exception.code, 2)


class GuestProviderConfig(unittest.TestCase):
    def test_default_needs_no_command(self):
        self.assertIsNone(guest_provider_config_command(parse_provider("openai-compat/default")))

    def test_fresh_guest_declares_selected_name_with_empty_settings(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "guest"
            output = guest_shell(home, guest_provider_config_command(parse_provider("openai-compat/work")))
            config = json.loads((home / ".bruh/config.yaml").read_text())
        self.assertEqual(config, {"version": 1, "providers": {"openai-compat": {"default": {}, "work": {}}}})
        self.assertEqual(output, PROVIDER_CONFIG_READY + "\n")

    def test_existing_configs_are_not_read_changed_or_logged(self):
        for original in (
            '{"providers":{"openai-compat":{"work":{"auth_path":"/private/login"}}},"secret":"test-secret"}\n',
            'providers:\n  openai-compat:\n    work:\n      auth_path: /private/login\nsecret: test-secret\n',
            'tools:\n  mode: minimal\n# no named instance: leave registry lookup to bruh\n',
        ):
            with self.subTest(original=original), tempfile.TemporaryDirectory() as tmp:
                home = Path(tmp)
                path = home / ".bruh/config.yaml"
                path.parent.mkdir()
                path.write_text(original)
                # The preparer must not need to read a possibly secret config.
                path.chmod(0)
                try:
                    output = guest_shell(home, guest_provider_config_command(parse_provider("openai-compat/work")))
                finally:
                    path.chmod(0o600)
                self.assertEqual(path.read_text(), original)
                self.assertEqual(output, PROVIDER_CONFIG_READY + "\n")
                self.assertNotIn("test-secret", output)

    def test_dangling_config_symlink_is_not_replaced(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            path = home / ".bruh/config.yaml"
            path.parent.mkdir()
            target = home / "not-created.yaml"
            path.symlink_to(target)
            guest_shell(home, guest_provider_config_command(parse_provider("openai-compat/work")))
            self.assertTrue(path.is_symlink())
            self.assertFalse(target.exists())


class BrowserProviders(unittest.TestCase):
    def command(self, argv):
        args = browser.parse_args(argv)
        return args, browser.bruh_command("bruh", "use the browser", "/tmp/profile", args)

    def test_default_and_auto_claude_use_explicit_instances(self):
        for argv, expected in (
            ([], "openai-compat/default"),
            (["-m", "gpt-5.6-sol"], "openai-compat/default"),
            (["-m", "claude-opus-5"], "anthropic/default"),
        ):
            with self.subTest(argv=argv):
                args, command = self.command(argv)
                self.assertEqual(command[command.index("--provider") + 1], expected)
                self.assertEqual(browser.bruh_provider(args), parse_provider(expected))

    def test_named_instance_wins_over_claude_inference(self):
        args, command = self.command(["-p", "anthropic/work", "-m", "claude-opus-5"])
        self.assertEqual(args.provider, {"type": "anthropic", "name": "work"})
        self.assertEqual(command[command.index("--provider") + 1], "anthropic/work")
        _, command = self.command(["-p", "openai-compat/other", "-m", "claude-opus-5"])
        self.assertEqual(command[command.index("--provider") + 1], "openai-compat/other")

    def test_run_metadata_keeps_selected_pair(self):
        for argv, expected in (
            ([], "openai-compat/default"),
            (["-m", "claude-opus-5"], "anthropic/default"),
            (["-p", "openai-compat/work"], "openai-compat/work"),
        ):
            with self.subTest(argv=argv):
                args = browser.parse_args(argv)
                keys = {"OPENAI_API_KEY": "test-openai", "ANTHROPIC_API_KEY": "test-anthropic", "GH_TOKEN": "leak"}
                with mock.patch.object(browser.subprocess, "run", return_value=types.SimpleNamespace(stdout="", stderr="")) as run, \
                        mock.patch.dict(os.environ, keys):
                    row = browser.run_one("bruh", {"task": "click-button", "instruction": "click"}, 12345, args)
                self.assertEqual(row["provider"], parse_provider(expected))
                command = run.call_args.args[0]
                self.assertEqual(command[command.index("--provider") + 1], expected)
                env = run.call_args.kwargs["env"]
                variable = "ANTHROPIC_API_KEY" if expected.startswith("anthropic") else "OPENAI_API_KEY"
                self.assertEqual({k for k in env if k.endswith(("_API_KEY", "_TOKEN"))}, {variable})
                self.assertNotEqual(env["HOME"], os.environ.get("HOME"))

    def test_kimi_code_keys_are_refused_for_browser_tasks(self):
        args = browser.parse_args(["-p", "kimi-code/default"])
        with mock.patch.object(browser.subprocess, "run") as run, \
                mock.patch.dict(os.environ, {"KIMI_CODE_API_KEY": "test-kimi"}):
            with self.assertRaisesRegex(SystemExit, "kimi-code is not supported"):
                browser.run_one("bruh", {"task": "click-button", "instruction": "click"}, 12345, args)
        run.assert_not_called()

    def test_custom_browser_launch_uses_only_explicit_settings_and_env(self):
        with tempfile.TemporaryDirectory() as tmp:
            settings = Path(tmp) / "fixture.json"
            settings.write_text('{"endpoint":"local-fixture","tuning":{"test":true}}')
            args = browser.parse_args(["-p", "Custom_2/work", "--bruh", "/test/custom-bruh",
                                       "--provider-settings", str(settings), "--provider-env", "FIXTURE_TOKEN",
                                       "--provider-env", "FIXTURE_ENDPOINT"])
            observed = {}

            def run(command, *, env, **kwargs):
                observed.update(env)
                path = Path(env["HOME"]) / ".bruh/config.yaml"
                self.assertEqual(json.loads(path.read_text())["providers"], {
                    "Custom_2": {"work": {"endpoint": "local-fixture", "tuning": {"test": True}}},
                })
                self.assertEqual(path.stat().st_mode & 0o777, 0o600)
                self.assertEqual(command[0], args.bruh)
                self.assertEqual(command[command.index("--provider") + 1], "Custom_2/work")
                return types.SimpleNamespace(stdout="", stderr="")

            parent = {"FIXTURE_TOKEN": "key", "FIXTURE_ENDPOINT": "endpoint", "ANTHROPIC_API_KEY": "canary"}
            with mock.patch.object(browser.subprocess, "run", side_effect=run), mock.patch.dict(os.environ, parent):
                row = browser.run_one(args.bruh, {"task": "click-button", "instruction": "click"}, 12345, args)
            self.assertEqual(row["provider"], {"type": "Custom_2", "name": "work"})
            self.assertEqual(observed["FIXTURE_TOKEN"], "key")
            self.assertEqual(observed["FIXTURE_ENDPOINT"], "endpoint")
            self.assertNotIn("ANTHROPIC_API_KEY", observed)

    def test_explicit_browser_environment_cannot_enable_kimi_code(self):
        with tempfile.TemporaryDirectory() as tmp:
            for provider, variable, message in (
                ("kimi-code/work", "OTHER_KEY", "kimi-code is not supported"),
                ("Custom_2/work", "KIMI_CODE_API_KEY", "KIMI_CODE_API_KEY is not supported"),
            ):
                args = browser.parse_args(["-p", provider, "--provider-env", variable])
                with self.subTest(provider=provider), self.assertRaisesRegex(SystemExit, message):
                    browser.agent_env(tmp, args)

    def test_claude_prompt_flag_is_not_a_provider_selector(self):
        with tempfile.TemporaryDirectory() as tmp:
            command = browser.claude_command("a prompt / not an identity", tmp, browser.parse_args([]))
        self.assertEqual(command[:3], ["claude", "-p", "a prompt / not an identity"])


@unittest.skipIf(harbor is None, HARBOR_SKIP)
class HarborProviders(unittest.TestCase):
    def setUp(self):
        # The host's own selection must not leak into a trial's: everything a
        # case means is in its extra_env.
        clean = {k: v for k, v in os.environ.items() if not k.startswith(("BRUH_", "CLAUDE_CODE_OAUTH")) and not k.endswith("_API_KEY")}
        patcher = mock.patch.dict(os.environ, clean, clear=True)
        patcher.start()
        self.addCleanup(patcher.stop)

    def agent(self, model="anthropic/claude-opus-5", env=None, **kwargs):
        logs = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, logs, True)
        return harbor.Bruh(logs_dir=logs, model_name=model, extra_env=env or {}, **kwargs)

    def guest_agent(self, home, selector, **kwargs):
        agent = self.agent(env={
            "BRUH_PROVIDER": selector,
            "ANTHROPIC_API_KEY": "test-anthropic-key",
            "OPENAI_API_KEY": "test-openai-key",
        }, **kwargs)
        launched = []

        async def execute(environment, *, command, env=None):
            if "bruh --provider " in command:
                config = home / ".bruh/config.yaml"
                launched.append({"config": config.read_text() if config.exists() else None,
                                 "env": env, "command": command})
                return types.SimpleNamespace(stdout="")
            return types.SimpleNamespace(stdout=guest_shell(home, command))

        async def upload(environment, *, content, remote_path, filename):
            Path(remote_path).write_text(content)

        agent.exec_as_agent = mock.AsyncMock(side_effect=execute)
        agent._upload_config_text = mock.AsyncMock(side_effect=upload)
        return agent, launched

    def test_named_guest_setup_declares_instance_before_launch(self):
        for kind, variable, key in (("openai-compat", "OPENAI_API_KEY", "test-openai-key"),
                                    ("anthropic", "ANTHROPIC_API_KEY", "test-anthropic-key")):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as tmp:
                home = Path(tmp) / "guest"
                home.mkdir()
                agent, launched = self.guest_agent(home, f"{kind}/work")
                asyncio.run(agent.run("do the task", object(), types.SimpleNamespace()))
                self.assertEqual(len(launched), 1)
                config = json.loads(launched[0]["config"])
                self.assertEqual(config["providers"][kind], {"default": {}, "work": {}})
                self.assertFalse((home / ".bruh/config.yaml.tbench").exists())
                self.assertEqual(launched[0]["env"], {variable: key})

    def test_existing_guest_settings_are_never_replaced(self):
        for original in (
            '{"providers":{"anthropic":{"work":{"auth_path":"/private/login"}}},"secret":"test-secret"}\n',
            'providers:\n  anthropic:\n    work:\n      auth_path: /private/login\nsecret: test-secret\n',
        ):
            with self.subTest(original=original), tempfile.TemporaryDirectory() as tmp:
                home = Path(tmp) / "guest"
                config = home / ".bruh/config.yaml"
                config.parent.mkdir(parents=True)
                config.write_text(original)
                agent, launched = self.guest_agent(home, "anthropic/work")
                with self.assertRaisesRegex(RuntimeError, "refusing to replace"):
                    asyncio.run(agent.run("do the task", object(), types.SimpleNamespace()))
                self.assertEqual(launched, [])
                self.assertEqual(config.read_text(), original)
                self.assertFalse((home / ".bruh/config.yaml.tbench").exists())
                for call in agent.exec_as_agent.call_args_list:
                    self.assertNotIn("test-secret", call.kwargs["command"])

    def test_instructions_reach_the_guest_and_never_replace_shipped_ones(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "guest"
            home.mkdir()
            agent, launched = self.guest_agent(home, "anthropic/default", instructions="Act.\n")
            asyncio.run(agent.run("do the task", object(), types.SimpleNamespace()))
            self.assertEqual((home / ".bruh/AGENTS.md").read_text(), "Act.\n")
            self.assertEqual(len(launched), 1)
            agent, launched = self.guest_agent(home, "anthropic/default", instructions="Other.")
            with self.assertRaisesRegex(RuntimeError, "refusing to replace"):
                asyncio.run(agent.run("do the task", object(), types.SimpleNamespace()))
            self.assertEqual(launched, [])
            self.assertEqual((home / ".bruh/AGENTS.md").read_text(), "Act.\n")
            self.assertFalse((home / ".bruh/AGENTS.md.tbench").exists())

    def test_default_guest_setup_leaves_config_alone(self):
        for original in (None, "tools:\n  mode: minimal\n"):
            with self.subTest(original=original), tempfile.TemporaryDirectory() as tmp:
                home = Path(tmp) / "guest"
                home.mkdir()
                config = home / ".bruh/config.yaml"
                if original is not None:
                    config.parent.mkdir()
                    config.write_text(original)
                agent, launched = self.guest_agent(home, "anthropic/default")
                asyncio.run(agent.run("do the task", object(), types.SimpleNamespace()))
                self.assertEqual(launched[0]["config"], original)
                # Only the instruction is uploaded, never a config.
                self.assertEqual([c.kwargs["filename"].startswith("prompt-")
                                  for c in agent._upload_config_text.call_args_list], [True])

    def test_variant_kwargs_compose_one_guest_config(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "guest"
            home.mkdir()
            variant = Path(tmp) / "variant.yaml"
            variant.write_text(
                "compaction:\n  strategy: summary\n  strategies:\n    summary: {structured_output: true}\n"
                "tools:\n  mode: minimal\n"
            )
            agent, launched = self.guest_agent(
                home, "openai-compat/work", tool_mode="script", config=str(variant), reasoning_effort="high", only="script")
            asyncio.run(agent.run("do the task", object(), types.SimpleNamespace()))
            config = json.loads(launched[0]["config"])
            self.assertEqual(config, {
                "version": 1,
                "compaction": {"strategy": "summary", "strategies": {"summary": {"structured_output": True}}},
                # tool_mode wins over the file: it is the arm's own setting.
                "tools": {"mode": "script"},
                "providers": {"openai-compat": {"default": {}, "work": {}}},
            })
            command = shlex.split(launched[0]["command"].split("2>&1")[0].split("{", 1)[1])
            self.assertEqual(command[command.index("--effort") + 1], "high")
            self.assertEqual(command[command.index("--only") + 1], "script")

    def test_instruction_goes_in_through_an_uploaded_file_on_stdin(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "guest"
            home.mkdir()
            agent, launched = self.guest_agent(home, "anthropic/default")
            asyncio.run(agent.run("do the task; don't 'quote' $(this)", object(), types.SimpleNamespace()))
            bruh = launched[0]["command"].split("2>&1")[0].split("{", 1)[1]
            # Not in argv: a newer bruh refuses words that are not a command.
            self.assertNotIn("do the task", bruh)
            self.assertNotIn(" -p ", bruh)
            words = shlex.split(bruh)
            self.assertEqual(words[-2:-1], ["--prompt-stdin"])
            path = words[-1].removeprefix("<")
            self.assertTrue(path.startswith(f"{home}/.bruh/prompt-"), path)
            self.assertEqual(Path(path).read_text(), "do the task; don't 'quote' $(this)")

    def test_exit_status_is_bruh_not_tee(self):
        for status in (0, 3):
            with self.subTest(status=status), tempfile.TemporaryDirectory() as tmp:
                tmp = Path(tmp)
                bindir = tmp / "bin"
                bindir.mkdir()
                fake = bindir / "bruh"
                fake.write_text(f"#!/bin/sh\necho working\nexit {status}\n")
                fake.chmod(0o755)
                agent = self.agent(env={"ANTHROPIC_API_KEY": "test-key"},
                                   environment_logs_dir=PurePosixPath(tmp / "logs"))
                agent._guest_home = mock.AsyncMock(return_value=str(tmp))
                agent.exec_as_agent = mock.AsyncMock()

                async def upload(environment, *, content, remote_path, filename):
                    # The `mkdir -p` before it went to the mocked exec.
                    Path(remote_path).parent.mkdir(parents=True, exist_ok=True)
                    Path(remote_path).write_text(content)

                agent._upload_config_text = mock.AsyncMock(side_effect=upload)
                asyncio.run(agent.run("do the task", object(), types.SimpleNamespace()))
                command = agent.exec_as_agent.call_args.kwargs["command"]
                done = subprocess.run(["sh", "-c", command], capture_output=True, text=True,
                                      env={**os.environ, "PATH": f"{bindir}:{os.environ['PATH']}"})
                self.assertEqual(done.returncode, status, done.stderr)
                self.assertEqual((tmp / "logs" / "bruh.txt").read_text(), "working\n")

    def test_vendor_mapping_uses_default_pairs(self):
        for vendor, kind in (
            ("anthropic", "anthropic"), ("openai", "openai-compat"), ("moonshot", "kimi-code"),
        ):
            with self.subTest(vendor=vendor):
                self.assertEqual(self.agent(f"{vendor}/model")._provider, {"type": kind, "name": "default"})

    def test_named_override_is_preserved_and_old_kind_is_rejected(self):
        agent = self.agent(env={"BRUH_PROVIDER": "anthropic/work"})
        self.assertEqual(agent._provider, {"type": "anthropic", "name": "work"})
        with self.assertRaisesRegex(ValueError, "type/name"):
            self.agent(env={"BRUH_PROVIDER": "anthropic"})._provider

    def test_named_instances_use_type_for_api_key_variable(self):
        for kind, variable in (("anthropic", "ANTHROPIC_API_KEY"), ("openai-compat", "OPENAI_API_KEY"),
                               ("kimi-code", "KIMI_CODE_API_KEY")):
            with self.subTest(kind=kind):
                agent = self.agent(env={"BRUH_PROVIDER": f"{kind}/work", variable: "test-key"})
                self.assertEqual(agent._credential_env(), {variable: "test-key"})
                with self.assertRaisesRegex(ValueError, variable):
                    self.agent(env={"BRUH_PROVIDER": f"{kind}/work"})._credential_env()

    def test_custom_trial_config_and_credential_values_are_not_command_arguments(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "guest"
            home.mkdir()
            config = Path(tmp) / "custom-config.json"
            config.write_text('{"providers":{"Custom_2":{"work":{"test_mode":true}}}}')
            with mock.patch.dict(os.environ, {"CUSTOM_CREDENTIAL": "fixture canary ' \n", "GH_TOKEN": "unrelated"}):
                agent, launched = self.guest_agent(home, "Custom_2/work", model="fixture/test-model",
                                                   binary="/test/custom-bruh", config=str(config),
                                                   provider_env=["CUSTOM_CREDENTIAL"])
                self.assertEqual(agent._binary, Path("/test/custom-bruh"))
                asyncio.run(agent.run("do the task", object(), types.SimpleNamespace()))
            self.assertEqual(launched[0]["env"], {})
            self.assertIn("--provider Custom_2/work --model test-model", launched[0]["command"])
            self.assertEqual(json.loads(launched[0]["config"])["providers"], {
                "Custom_2": {"work": {"test_mode": True}},
            })
            [upload] = [c.kwargs for c in agent._upload_config_text.call_args_list
                        if c.kwargs["filename"].startswith("provider-")]
            self.assertEqual(upload["content"], "export CUSTOM_CREDENTIAL=" + shlex.quote("fixture canary ' \n") + "\n")
            for call in agent.exec_as_agent.call_args_list:
                self.assertNotIn("fixture canary", call.kwargs["command"])
                self.assertNotIn("GH_TOKEN", call.kwargs["command"])

    def test_unusable_guest_home_stops_the_run(self):
        agent = self.agent()
        agent.exec_as_agent = mock.AsyncMock(return_value=types.SimpleNamespace(stdout="\n"))
        with self.assertRaisesRegex(RuntimeError, "no usable"):
            asyncio.run(agent._guest_home(object()))

    def test_run_formats_selector_only_at_launch(self):
        for selector in ("openai-compat/default", "openai-compat/work"):
            with self.subTest(selector=selector):
                agent = self.agent("openai/model", {"BRUH_PROVIDER": selector})
                agent._guest_home = mock.AsyncMock(return_value="/home/agent")
                agent._credential_env = mock.Mock(return_value={})
                agent._install_config = mock.AsyncMock()
                agent.exec_as_agent = mock.AsyncMock()
                agent._upload_config_text = mock.AsyncMock()
                asyncio.run(agent.run("do the task", object(), types.SimpleNamespace()))
                command = agent.exec_as_agent.call_args.kwargs["command"]
                argv = shlex.split(command.split("{", 1)[1].split("2>&1")[0])
                self.assertEqual(argv[argv.index("--provider") + 1], selector)

    def test_task_skills_reach_bruh(self):
        # Harbor refuses a task with skills_dir for an agent without the capability.
        self.assertTrue(harbor.Bruh.capabilities.skills)
        for skills_dir, expected in ((None, None), ("/app/my site/.agents/skills", "/app/my site/.agents/skills")):
            with self.subTest(skills_dir=skills_dir):
                agent = self.agent(env={"ANTHROPIC_API_KEY": "test-key"}, skills_dir=skills_dir)
                agent._guest_home = mock.AsyncMock(return_value="/home/agent")
                agent.exec_as_agent = mock.AsyncMock()
                agent._upload_config_text = mock.AsyncMock()
                asyncio.run(agent.run("do the task", object(), types.SimpleNamespace()))
                command = agent.exec_as_agent.call_args.kwargs["command"]
                argv = shlex.split(command.split("{", 1)[1].split("2>&1")[0])
                if expected is None:
                    self.assertNotIn("--skills-dir", argv)
                else:
                    self.assertEqual(argv[argv.index("--skills-dir") + 1], expected)
                    self.assertLess(argv.index("--skills-dir"), argv.index("--session"))

    def test_task_mcp_servers_reach_bruh(self):
        from harbor.models.task.config import MCPServerConfig

        # Harbor refuses a task with MCP servers for an agent without the capability,
        # and one with HTTP headers without mcp_http_headers, which bruh cannot honour.
        self.assertTrue(harbor.Bruh.capabilities.mcp_servers)
        self.assertFalse(harbor.Bruh.capabilities.mcp_http_headers)
        servers = [
            # TB 4.1 medical-claims-processing, verbatim.
            MCPServerConfig(name="playwright", transport="sse", url="http://playwright-mcp:3080/sse"),
            MCPServerConfig(name="local", transport="streamable-http", url="http://127.0.0.1:8931/mcp"),
            MCPServerConfig(name="tool", transport="stdio", command="npx", args=["-y", "server", "--flag"]),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "guest"
            home.mkdir()
            agent, launched = self.guest_agent(home, "anthropic/default", mcp_servers=servers,
                                               config={"mcp": {"other": {"stdio": {"command": "x"}}}})
            asyncio.run(agent.run("do the task", object(), types.SimpleNamespace()))
            config = json.loads(launched[0]["config"])
            self.assertEqual(config["mcp"]["servers"], {
                "other": {"stdio": {"command": "x"}},
                "playwright": {"http": {"url": "http://playwright-mcp:3080/sse", "transport": "sse",
                                        "allow_insecure_http": True}},
                "local": {"http": {"url": "http://127.0.0.1:8931/mcp", "transport": "streamable_http"}},
                "tool": {"stdio": {"command": "npx", "args": ["-y", "server", "--flag"]}},
            })
            context = types.SimpleNamespace()
            agent.populate_context_post_run(context)
            self.assertEqual(context.metadata["mcp_servers"], ["local", "playwright", "tool"])
        clash = self.agent(env={"ANTHROPIC_API_KEY": "test-key"}, mcp_servers=servers[:1],
                           config={"mcp": {"servers": {"playwright": {"stdio": {"command": "x"}}}}})
        with self.assertRaisesRegex(ValueError, "playwright"):
            clash.guest_config()
        headed = self.agent(env={"ANTHROPIC_API_KEY": "test-key"}, mcp_servers=[MCPServerConfig(
            name="auth", url="https://mcp.example/mcp", headers={"Authorization": "Bearer ${TOKEN}"})])
        with self.assertRaisesRegex(ValueError, "headers"):
            headed.guest_config()
        self.assertIsNone(self.agent().guest_config())

    @unittest.skipUnless(BRUH_BINARY.is_file(), "needs a bruh binary: set BRUH_TEST_BINARY")
    def test_bruh_accepts_task_mcp_config(self):
        from harbor.models.task.config import MCPServerConfig

        agent = self.agent(env={"ANTHROPIC_API_KEY": "test-key"}, mcp_servers=[
            MCPServerConfig(name="playwright", transport="sse", url="http://playwright-mcp:3080/sse"),
            MCPServerConfig(name="tool", transport="stdio", command="npx", args=["-y", "server"]),
        ])
        config = agent.guest_config()
        # Disabled servers are validated but never started: no process, no DNS.
        for server in config["mcp"]["servers"].values():
            server["enabled"] = False

        def start(config):
            with tempfile.TemporaryDirectory() as tmp:
                home = Path(tmp)
                (home / ".bruh").mkdir()
                (home / ".bruh/config.yaml").write_text(json.dumps(config))
                # No prompt on stdin: bruh loads the config, then exits at EOF
                # without a model request. A rejected config stops it first.
                return subprocess.run([str(BRUH_BINARY), "--provider", "anthropic/default", "--model", "m",
                                       "--session", str(home / "s.jsonl")],
                                      stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=60,
                                      env={**os.environ, "HOME": str(home), "ANTHROPIC_API_KEY": "test-key"})

        done = start(config)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        # The control: the same config without the opt-in is refused, so the run
        # above did read and validate it.
        del config["mcp"]["servers"]["playwright"]["http"]["allow_insecure_http"]
        done = start(config)
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("allow_insecure_http", done.stdout + done.stderr)

    def test_context_metadata_reads_a_v3_journal(self):
        agent = self.agent(env={"BRUH_PROVIDER": "openai-compat/work"})
        session = agent.logs_dir / "bruh" / "session.jsonl"
        session.parent.mkdir()
        records = [
            {"format": "bruh-session", "version": 3, "meta": {}},
            {"kind": "item", "data": {"type": "message", "role": "user", "text": "go"}},
            {"kind": "batch", "data": [
                {"kind": "item", "data": {"type": "tool_call", "id": "c1", "name": "script", "args": "{}"}},
                {"kind": "usage", "data": {"input": 100, "cached_input": 0, "cache_write": 90, "output": 20, "reasoning": 5}},
            ]},
            {"kind": "batch", "data": [
                {"kind": "execution", "data": {"call_id": "c1", "calls": [
                    {"name": "bash", "arguments": "{}", "result": "", "is_error": False, "elapsed_ms": 40},
                    {"name": "edit", "arguments": "{}", "result": "", "is_error": True, "elapsed_ms": 2},
                ], "omitted": {"calls": 3, "failed": 1}}},
                {"kind": "item", "data": {"type": "tool_result", "id": "c1", "output": "x", "is_error": True}},
            ]},
            {"kind": "batch", "data": [
                {"kind": "item", "data": {"type": "tool_call", "id": "c2", "name": "edit", "args": "{}"}},
                {"kind": "usage", "data": {"input": 160, "cached_input": 90, "cache_write": 60, "output": 30}},
            ]},
            {"kind": "auxiliary_usage", "data": {"input": 7, "cached_input": 0, "cache_write": 0, "output": 3}},
            {"kind": "compacted", "data": []},
        ]
        # A killed run leaves half a line, and an unanswered call, behind.
        session.write_text("\n".join(json.dumps(r) for r in records) + '\n{"kind":"batch","data":[{"ki')
        context = types.SimpleNamespace()
        agent.populate_context_post_run(context)
        meta = context.metadata
        self.assertEqual(meta["provider"], {"type": "openai-compat", "name": "work"})
        self.assertEqual((context.n_input_tokens, context.n_cache_tokens, context.n_output_tokens), (267, 90, 53))
        self.assertEqual((meta["steps"], meta["context_final"], meta["context_peak"]), (2, 160, 160))
        self.assertEqual(meta["cache_write"], 150)
        self.assertEqual(meta["tool_calls"], {"script": 1, "edit": 1})
        self.assertEqual(meta["tool_errors"], {"script": 1})
        self.assertEqual(meta["nested_calls"], {"bash": 1, "edit": 1, "(omitted)": 3})
        self.assertEqual(meta["nested_errors"], {"edit": 1, "(omitted)": 1})
        # One failed nested edit out of one nested edit and one direct one.
        self.assertEqual(meta["edit_failure_rate"], 0.5)
        self.assertEqual(meta["compactions"], 1)
        # And the same journal as an ATIF trajectory Harbor itself accepts.
        trajectory = json.loads((agent.logs_dir / "trajectory.json").read_text())
        self.assertEqual(trajectory["agent"]["name"], "bruh")
        self.assertEqual([s["source"] for s in trajectory["steps"]], ["user", "agent", "agent", "system"])
        self.assertEqual(trajectory["steps"][1]["observation"]["results"][0]["extra"]["tool_result_is_error"], True)

    def test_missing_session_is_reported_not_zeroed(self):
        agent = self.agent()
        context = types.SimpleNamespace()
        agent.populate_context_post_run(context)
        self.assertFalse(context.metadata["session_found"])
        self.assertFalse(hasattr(context, "n_input_tokens"))


class ClaudeSubscriptionAuth(unittest.TestCase):
    """The guest's Claude sign-in: no refresh token, refreshed on the host when short-lived."""

    def setUp(self):
        from bench.harbor import claude_auth
        self.auth = claude_auth
        self.dir = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.dir)
        self.path = self.dir / "credentials.json"
        self.lock = self.dir / "lock"

    def write(self, expires_in_ms):
        now = int(__import__("time").time() * 1000)
        self.path.write_text(json.dumps({"other": {"keep": True}, "claudeAiOauth": {
            "accessToken": "old-access", "refreshToken": "old-refresh",
            "refreshTokenExpiresAt": now + 10**9, "expiresAt": now + expires_in_ms,
            "scopes": ["user:inference"], "subscriptionType": "max"}}))

    def guest(self, refresh):
        return json.loads(self.auth.guest_text(self.path, refresh=refresh, lock=self.lock))

    def test_long_lived_token_is_uploaded_without_refresh_token(self):
        self.write(5 * 3600 * 1000)
        guest = self.guest(lambda token: self.fail("no refresh expected"))
        self.assertEqual(list(guest), ["claudeAiOauth"])
        oauth = guest["claudeAiOauth"]
        self.assertEqual(oauth["accessToken"], "old-access")
        self.assertNotIn("refreshToken", oauth)
        self.assertNotIn("refreshTokenExpiresAt", oauth)
        self.assertEqual(oauth["subscriptionType"], "max")

    def test_short_lived_token_is_refreshed_and_saved_on_the_host(self):
        self.write(30 * 60 * 1000)
        seen = []
        guest = self.guest(lambda token: seen.append(token) or {
            "access_token": "new-access", "refresh_token": "new-refresh", "expires_in": 28800})
        self.assertEqual(seen, ["old-refresh"])
        self.assertEqual(guest["claudeAiOauth"]["accessToken"], "new-access")
        self.assertNotIn("refreshToken", guest["claudeAiOauth"])
        host = json.loads(self.path.read_text())
        self.assertEqual(host["other"], {"keep": True})
        self.assertEqual(host["claudeAiOauth"]["refreshToken"], "new-refresh")
        self.assertEqual(host["claudeAiOauth"]["accessToken"], "new-access")
        self.assertEqual(host["claudeAiOauth"]["scopes"], ["user:inference"])
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)
        self.assertEqual([p.name for p in self.dir.iterdir() if p.suffix == ".tmp"], [])

    def test_sign_in_changed_during_refresh_is_not_overwritten(self):
        self.write(30 * 60 * 1000)

        def refresh(token):
            data = json.loads(self.path.read_text())
            data["claudeAiOauth"]["accessToken"] = "relogin"
            self.path.write_text(json.dumps(data))
            return {"access_token": "new-access", "expires_in": 3600}

        with self.assertRaisesRegex(RuntimeError, "changed while refreshing"):
            self.guest(refresh)
        self.assertEqual(json.loads(self.path.read_text())["claudeAiOauth"]["accessToken"], "relogin")

    def test_errors_never_carry_tokens(self):
        self.write(30 * 60 * 1000)
        with self.assertRaises(RuntimeError) as caught:
            self.guest(lambda token: {"access_token": ""})
        self.assertNotIn("old-", str(caught.exception))

    def test_sync_keeps_a_sanitized_private_copy_current(self):
        self.write(5 * 3600 * 1000)
        cache = self.dir / "cache"
        target = self.auth.sync(self.path, cache_dir=cache, lock=self.lock,
                                refresh=lambda token: self.fail("no refresh expected"))
        self.assertEqual(target, cache / ".credentials.json")
        self.assertEqual(target.stat().st_mode & 0o777, 0o600)
        self.assertEqual(cache.stat().st_mode & 0o777, 0o700)
        copy = json.loads(target.read_text())
        self.assertEqual(list(copy), ["claudeAiOauth"])
        self.assertNotIn("refreshToken", copy["claudeAiOauth"])
        self.assertEqual(copy["claudeAiOauth"]["accessToken"], "old-access")
        # The host refreshes (here: a short lifetime forces it); the copy follows.
        data = json.loads(self.path.read_text())
        data["claudeAiOauth"]["expiresAt"] = 0
        self.path.write_text(json.dumps(data))
        self.auth.sync(self.path, cache_dir=cache, lock=self.lock,
                       refresh=lambda token: {"access_token": "new-access", "expires_in": 28800})
        copy = json.loads(target.read_text())
        self.assertEqual(copy["claudeAiOauth"]["accessToken"], "new-access")
        self.assertNotIn("refreshToken", copy["claudeAiOauth"])
        self.assertEqual(json.loads(self.path.read_text())["claudeAiOauth"]["refreshToken"], "old-refresh")
        self.assertEqual(sorted(p.name for p in cache.iterdir()), [".credentials.json"])

    def test_mount_is_the_copy_directory_read_only_never_the_host_file(self):
        mount = self.auth.mount(self.dir / "cache")
        self.assertEqual(mount, {"type": "bind", "source": str(self.dir / "cache"),
                                 "target": self.auth.GUEST_DIR, "read_only": True})
        self.assertNotEqual(Path(mount["source"]), self.auth.default_path().parent)

    def test_claude_vendor_is_file_authenticated(self):
        from bench.harbor.provider import credentials, selected_provider
        provider = selected_provider("claude/claude-sonnet-5-6", None)
        self.assertEqual(provider, {"type": "claude-subscription", "name": "default"})
        self.assertEqual(credentials(provider, lambda name: None, None, has_config=False), {})


class OSWorldProviders(unittest.TestCase):
    def test_default_and_named_launch_selectors(self):
        for argv, expected in (([], "openai-compat/default"), (["-p", "openai-compat/work"], "openai-compat/work")):
            with self.subTest(argv=argv):
                args = osworld.parse_args(argv)
                self.assertEqual(args.provider, parse_provider(expected))
                command = shlex.split(osworld.bruh_launch("do the task", args.provider, "model", "desktop"))
                self.assertEqual(command[command.index("--provider") + 1], expected)
                self.assertEqual(command[-2:], ["-p", "do the task"])
                self.assertEqual(command[command.index("--only") + 1], "desktop")

    def test_named_instances_use_type_for_credential_environment(self):
        cases = (
            ("openai-compat/work", {"OPENAI_API_KEY": "test-key", "OPENAI_MODEL": "model"}),
            ("anthropic/work", {"ANTHROPIC_API_KEY": "test-key"}),
        )
        for selector, expected in cases:
            with self.subTest(selector=selector), mock.patch.dict(os.environ, expected, clear=True):
                self.assertEqual(osworld.credential(parse_provider(selector)), expected)

    def test_named_instances_still_enforce_type_auth_requirements(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            with self.assertRaisesRegex(SystemExit, "OPENAI_API_KEY"):
                osworld.credential(parse_provider("openai-compat/work"))
        with self.assertRaisesRegex(SystemExit, "unknown/work has no credential channel"):
            osworld.credential(parse_provider("unknown/work"))
        with self.assertRaisesRegex(SystemExit, "kimi-code/default has no credential channel"):
            osworld.credential(parse_provider("kimi-code/default"))

    def test_osworld_custom_auth_is_explicit_and_never_enables_kimi_code(self):
        with mock.patch.dict(os.environ, {"CUSTOM_TOKEN": "key", "KIMI_CODE_API_KEY": "canary"}, clear=True):
            custom = parse_provider("Custom_2/work")
            self.assertEqual(osworld.credential(custom, ["CUSTOM_TOKEN"]), {"CUSTOM_TOKEN": "key"})
            self.assertEqual(osworld.credential(custom, has_settings=True), {})
            with self.assertRaisesRegex(SystemExit, "has no credential channel"):
                osworld.credential(parse_provider("kimi-code/work"), ["CUSTOM_TOKEN"], has_settings=True)
            with self.assertRaisesRegex(SystemExit, "KIMI_CODE_API_KEY is not supported"):
                osworld.credential(custom, ["KIMI_CODE_API_KEY"])

    def guest_environment(self, home):
        staged = {}

        def upload(steps):
            for step in steps:
                for file in step["parameters"]["files"]:
                    target = Path(file["path"])
                    if target.name.startswith("bruh-provider-"):
                        staged[str(target)] = str(home / target.name)
                        target = Path(staged[str(target)])
                    if target.is_relative_to(home):
                        target.parent.mkdir(parents=True, exist_ok=True)
                        target.write_bytes(Path(file["local_path"]).read_bytes())

        def execute(env, command, timeout=60):
            if command.startswith("chmod 755"):
                return "installed"
            for guest, local in staged.items():
                command = command.replace(guest, local)
            try:
                return guest_shell(home, command)
            except subprocess.CalledProcessError as error:
                return error.stdout

        env = types.SimpleNamespace(setup_controller=types.SimpleNamespace(setup=mock.Mock(side_effect=upload)))
        return env, execute

    def test_named_install_prepares_guest_config(self):
        for kind in ("openai-compat", "anthropic"):
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as tmp:
                home = Path(tmp) / "guest"
                home.mkdir()
                env, execute = self.guest_environment(home)
                with mock.patch.object(osworld, "shell", side_effect=execute), \
                        mock.patch.object(osworld, "ensure_tools", return_value=[]):
                    osworld.install(env, "/test/bruh", parse_provider(f"{kind}/work"))
                config = json.loads((home / ".bruh/config.yaml").read_text())
                self.assertEqual(config["providers"][kind], {"default": {}, "work": {}})
                uploads = [call.args[0][0]["parameters"]["files"][0]["path"]
                           for call in env.setup_controller.setup.call_args_list]
                self.assertEqual(uploads, [osworld.GUEST_BIN])

    def test_named_install_preserves_existing_json_and_yaml_settings(self):
        for original in (
            '{"providers":{"openai-compat":{"work":{"auth_path":"/private/login"}}},"secret":"test-secret"}\n',
            'providers:\n  openai-compat:\n    work:\n      auth_path: /private/login\nsecret: test-secret\n',
            'tools:\n  mode: minimal\n# missing names remain missing\n',
        ):
            with self.subTest(original=original), tempfile.TemporaryDirectory() as tmp:
                home = Path(tmp)
                path = home / ".bruh/config.yaml"
                path.parent.mkdir()
                path.write_text(original)
                env, execute = self.guest_environment(home)
                with mock.patch.object(osworld, "shell", side_effect=execute) as shell, \
                        mock.patch.object(osworld, "ensure_tools", return_value=[]):
                    osworld.install(env, "/test/bruh", parse_provider("openai-compat/work"))
                self.assertEqual(path.read_text(), original)
                for call in shell.call_args_list:
                    self.assertNotIn("test-secret", call.args[1])

    def test_custom_osworld_settings_travel_as_a_file_without_replacing_config(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "guest"
            home.mkdir()
            path = home / ".bruh/config.yaml"
            env, execute = self.guest_environment(home)
            with mock.patch.object(osworld, "shell", side_effect=execute) as shell, \
                    mock.patch.object(osworld, "ensure_tools", return_value=[]):
                provider = parse_provider("Custom_2/default")
                osworld.install(env, "/test/custom-bruh", provider, settings={"fixture": "canary-value"})
                self.assertEqual(json.loads(path.read_text())["providers"], {
                    "Custom_2": {"default": {"fixture": "canary-value"}},
                })
                self.assertEqual(path.stat().st_mode & 0o777, 0o600)
                with self.assertRaisesRegex(RuntimeError, "will not replace"):
                    osworld.install(env, "/test/custom-bruh", provider, settings={"fixture": "different"})
                self.assertEqual(json.loads(path.read_text())["providers"]["Custom_2"]["default"]["fixture"], "canary-value")
                self.assertEqual(list(home.glob("bruh-provider-*")), [])
                for call in shell.call_args_list:
                    self.assertNotIn("canary-value", call.args[1])

    def test_default_and_claude_installs_leave_guest_config_alone(self):
        for agent, selector in (("bruh", "openai-compat/default"), ("claude", "anthropic/default")):
            for original in (None, "tools:\n  mode: minimal\n"):
                with self.subTest(agent=agent, original=original), tempfile.TemporaryDirectory() as tmp:
                    home = Path(tmp)
                    path = home / ".bruh/config.yaml"
                    if original is not None:
                        path.parent.mkdir()
                        path.write_text(original)
                    env, execute = self.guest_environment(home)
                    with mock.patch.object(osworld, "shell", side_effect=execute) as shell, \
                            mock.patch.object(osworld, "ensure_tools", return_value=[]):
                        osworld.install(env, "/test/agent", parse_provider(selector), agent=agent)
                    self.assertEqual(path.read_text() if path.exists() else None, original)
                    self.assertEqual(shell.call_count, 1)

    def test_named_config_setup_requires_acknowledgement(self):
        env = types.SimpleNamespace(setup_controller=types.SimpleNamespace(setup=mock.Mock()))
        with mock.patch.object(osworld, "shell", side_effect=["python3 unavailable"]):
            with self.assertRaisesRegex(RuntimeError, "named provider config"):
                osworld.install(env, "/test/bruh", parse_provider("openai-compat/work"))
        env.setup_controller.setup.assert_not_called()

    def test_main_records_pair_and_keeps_compute_provider_docker(self):
        for argv, expected in (
            ([], {"type": "openai-compat", "name": "default"}),
            (["-p", "openai-compat/work"], {"type": "openai-compat", "name": "work"}),
            (["-a", "claude"], {"type": "anthropic", "name": "default"}),
        ):
            with self.subTest(argv=argv), tempfile.TemporaryDirectory() as tmp, contextlib.ExitStack() as stack:
                vendor = Path(tmp) / "vendor"
                vendor.mkdir()
                out = Path(tmp) / "results"
                env = types.SimpleNamespace(
                    provider=types.SimpleNamespace(), reset=mock.Mock(), close=mock.Mock(), evaluate=lambda: 1.0,
                )
                desktop = types.ModuleType("desktop_env.desktop_env")
                desktop.DesktopEnv = mock.Mock(return_value=env)
                stack.enter_context(mock.patch.dict(sys.modules, {
                    "desktop_env": types.ModuleType("desktop_env"), "desktop_env.desktop_env": desktop,
                }))
                stack.enter_context(mock.patch.object(osworld, "VENDOR", vendor))
                stack.enter_context(mock.patch.object(osworld.os, "chdir"))
                stack.enter_context(mock.patch.object(sys, "path", list(sys.path)))
                stack.enter_context(mock.patch.object(osworld, "usermode_networking_works_too"))
                stack.enter_context(mock.patch.object(osworld, "tasks", return_value=[("os", "task", {"instruction": "do the task"})]))
                stack.enter_context(mock.patch.object(osworld, "guest_binary", return_value=Path("/test/bruh")))
                stack.enter_context(mock.patch.object(osworld, "claude_binary", return_value=Path("/test/claude")))
                credential = stack.enter_context(mock.patch.object(osworld, "credential", return_value={}))
                install = stack.enter_context(mock.patch.object(osworld, "install", return_value=[]))
                drive = stack.enter_context(mock.patch.object(osworld, "drive", return_value={"seconds": 1}))
                stack.enter_context(mock.patch.object(osworld, "trajectory", return_value={"calls": 1}))
                stack.enter_context(mock.patch.object(sys, "argv", ["run.py", "--out", str(out), "--allow-key-in-guest", *argv]))
                stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
                osworld.main()
                row = json.loads((out / "results.json").read_text())[0]
                self.assertEqual(row["provider"], expected)
                self.assertEqual(install.call_args.args[2], expected)
                self.assertEqual(drive.call_args.args[2], expected)
                desktop.DesktopEnv.assert_called_once()
                self.assertEqual(desktop.DesktopEnv.call_args.kwargs["provider_name"], "docker")
                credential.assert_called_once_with(expected)

    def test_a_real_run_needs_the_guest_key_opt_in(self):
        with mock.patch.object(sys, "argv", ["run.py", "--out", "/tmp/unused"]), \
                mock.patch.object(osworld.os, "chdir") as chdir:
            with self.assertRaisesRegex(SystemExit, "allow-key-in-guest"):
                osworld.main()
        chdir.assert_not_called()

    def test_the_key_reaches_the_guest_as_a_file_not_a_command(self):
        commands, uploads = [], []

        def shell(env, command, timeout=60):
            commands.append(command)
            if "nohup" in command:
                return "pid 123\n"
            if "kill -0" in command:
                return "done"
            return ""

        def setup(steps):
            for step in steps:
                for file in step["parameters"]["files"]:
                    uploads.append((file["path"], Path(file["local_path"]).read_text()))
        env = types.SimpleNamespace(client_password="password",
                                    setup_controller=types.SimpleNamespace(setup=setup))
        with mock.patch.object(osworld, "shell", side_effect=shell):
            osworld.drive(env, "do it", parse_provider("openai-compat/default"), "m",
                          {"OPENAI_API_KEY": "canary-key"}, 30)
        self.assertNotIn("canary-key", "\n".join(commands))
        self.assertEqual(uploads, [(osworld.GUEST_AGENT_ENV, "export OPENAI_API_KEY=canary-key\n")])
        self.assertIn(f"rm -f {osworld.GUEST_AGENT_ENV}", next(c for c in commands if "nohup" in c))

    def test_claude_prompt_flag_is_unchanged(self):
        command = shlex.split(osworld.claude_launch("a prompt / not an identity", "claude-opus-5"))
        self.assertEqual(command[:3], [osworld.GUEST_CLAUDE, "-p", "a prompt / not an identity"])


class ClaudeCodeSubscription(unittest.TestCase):
    def agent(self, **kwargs):
        from bench.harbor.claude_code import ClaudeCode
        logs = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, logs, True)
        env = {"ANTHROPIC_API_KEY": "fixture-key", "CLAUDE_CODE_OAUTH_TOKEN": "fixture-token"}
        kwargs.setdefault("extra_env", env)
        with mock.patch.dict(os.environ, env, clear=True):
            return ClaudeCode(logs_dir=logs, model_name="anthropic/claude-sonnet-5-6",
                              version="2.1.354", reasoning_effort="max", **kwargs)

    def test_the_subscription_arm_forwards_no_key_and_keeps_the_boards_flags(self):
        agent = self.agent(subscription=True)
        with mock.patch.dict(os.environ, {}, clear=True):
            env = agent._resolve_auth_env()
        self.assertFalse({"ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"} & env.keys())
        flags = agent.build_cli_flags()
        self.assertIn("--effort max", flags)
        self.assertNotIn("subscription", flags)

    def linked_run(self, mounted: bool, **kwargs):
        """Run the adapter with Harbor's own run stubbed; the link commands run in sh."""
        from bench.harbor import claude_code
        tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, tmp, True)
        mount = tmp / "mount"
        mount.mkdir()
        if mounted:
            (mount / claude_code.claude_auth.FILE).write_text("{}")
        agent = self.agent(environment_logs_dir=PurePosixPath(tmp / "logs"), **kwargs)

        async def run_sh(environment, command, **_):
            done = subprocess.run(["sh", "-c", command], capture_output=True, text=True)
            return types.SimpleNamespace(stdout=done.stdout, stderr=done.stderr, return_code=done.returncode)

        agent.exec_as_agent = mock.AsyncMock(side_effect=run_sh)
        with mock.patch.object(claude_code.claude_auth, "GUEST_DIR", str(mount)), \
                mock.patch.object(claude_code.HarborClaudeCode, "run", mock.AsyncMock()) as harbor_run:
            asyncio.run(agent.run("task", object(), types.SimpleNamespace()))
        return tmp / "logs" / "sessions" / claude_code.claude_auth.FILE, mount, harbor_run

    def test_the_sign_in_is_linked_where_harbor_points_claude_config_dir(self):
        link, mount, harbor_run = self.linked_run(True, subscription=True, extra_env={})
        self.assertTrue(link.is_symlink())
        self.assertEqual(os.readlink(link), str(mount / link.name))
        harbor_run.assert_awaited_once()

    def test_a_missing_mount_stops_the_trial(self):
        with self.assertRaisesRegex(RuntimeError, "no mounted Claude sign-in"):
            self.linked_run(False, subscription=True, extra_env={})

    def test_a_key_in_the_arms_env_stops_the_trial(self):
        with self.assertRaisesRegex(RuntimeError, "ANTHROPIC_API_KEY set for a subscription arm"):
            self.linked_run(True, subscription=True, extra_env={"ANTHROPIC_API_KEY": "fixture-key"})

    def test_nothing_is_linked_without_the_subscription(self):
        link, _, harbor_run = self.linked_run(True)
        self.assertFalse(link.exists() or link.is_symlink())
        harbor_run.assert_awaited_once()

    def test_without_it_the_key_still_goes_through(self):
        agent = self.agent()
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertEqual(agent._resolve_auth_env().get("ANTHROPIC_API_KEY"), "fixture-key")


if __name__ == "__main__":
    unittest.main()
