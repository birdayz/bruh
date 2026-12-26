"""Offline tests: fake servers, stub adb, web app, journal parsing, graders.

    uv run --no-project python -m unittest discover -s evals/script-discovery -p 'test_*.py' -v
"""

import json
import subprocess
import sys
import tempfile
import unittest
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import fake_adb  # noqa: E402
import fake_mcp  # noqa: E402
import run  # noqa: E402
import webapp  # noqa: E402
import world as W  # noqa: E402


class World(unittest.TestCase):
    """Calls fake servers in-process against a temporary state.jsonl."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.state = self.tmp / "state.jsonl"
        fake_mcp.STATE = self.state
        fake_mcp.POWER.clear()
        fake_mcp.POWER.update(W.initial_power())
        fake_mcp.SPOT.update(active=W.SPOTIFY_DEVICES[0]["id"], playing=False, context=None)

    def tearDown(self):
        fake_mcp.STATE = None

    def do(self, server, tool, **args):
        fake_mcp.SERVER = server
        result = fake_mcp.call(server, tool, args)
        self.assertFalse(result.get("isError"), result)
        return result

    def ctx(self, answer="", **kw):
        return run.Ctx(answer=answer, writes=W.writes(self.state), work=self.tmp, **kw)


class Servers(World):
    def test_surface_size_and_names(self):
        tools = [(s, t[0]) for s, ts in fake_mcp.TOOLS.items() for t in ts]
        self.assertEqual(len(fake_mcp.TOOLS), 16)
        self.assertTrue(120 <= len(tools) <= 140, len(tools))
        self.assertIn(("school-timetable", "report-absence"), tools)
        self.assertIn("home-router", fake_mcp.TOOLS)
        # Same-named distractors across servers.
        self.assertEqual({s for s, t in tools if t == "set_state"}, {"zigbee", "tuya", "torrent"})
        self.assertEqual({s for s, t in tools if t == "list_devices"}, {"zigbee", "tuya", "spotify"})
        builtins = {"agents", "bash", "browser", "compute", "context", "edit", "mcp", "models", "panel", "phone", "read",
                    "review", "self", "sessions", "skills", "speech", "tasks", "tools", "write"}
        self.assertFalse(builtins & set(fake_mcp.TOOLS), "a server name would shadow a script global")

    def test_result_styles(self):
        structured = self.do("crm", "list_customers")
        self.assertIn("structuredContent", structured)
        self.assertEqual(structured["structuredContent"]["next_cursor"], "10")
        as_text = self.do("home-router", "get_traffic", period="today")
        self.assertNotIn("structuredContent", as_text)
        traffic = json.loads(as_text["content"][0]["text"])
        self.assertIn("bytes", traffic["by_host"][0]["counters"]["download"])
        self.assertNotIn("hostname", traffic["by_host"][0]["host"])   # needs the join with list_hosts
        plain = self.do("chat", "list_channels")["content"][0]["text"]
        self.assertTrue(plain.startswith("#general"))

    def test_structured_results_follow_declared_top_level_schema(self):
        for server, tools in fake_mcp.TOOLS.items():
            for name, _, inp, out, _ in tools:
                if out is None or inp.get("required"):
                    continue
                value = fake_mcp.call(server, name, {})["structuredContent"]
                missing = set(out.get("required", [])) - set(value)
                self.assertFalse(missing, f"{server}.{name} misses {missing}")

    def test_errors_are_tool_results(self):
        fake_mcp.SERVER = "billing"
        r = fake_mcp.call("billing", "get_exchange_rate", {"source": "JPY", "target": "EUR"})
        self.assertTrue(r["isError"])
        r = fake_mcp.call("billing", "get_invoice", {"nope": 1})
        self.assertTrue(r["isError"])

    def test_stdio_protocol_and_state(self):
        msgs = [{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
                {"jsonrpc": "2.0", "method": "notifications/initialized"},
                {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
                {"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                 "params": {"name": "report-absence", "arguments": {"student_id": 4711, "date": "2026-10-19", "reason": "dentist"}}}]
        proc = subprocess.run([sys.executable, str(HERE / "fake_mcp.py"), "school-timetable", str(self.state)],
                              input="".join(json.dumps(m) + "\n" for m in msgs), capture_output=True, text=True, timeout=30)
        replies = [json.loads(x) for x in proc.stdout.splitlines()]
        self.assertEqual([r["id"] for r in replies], [1, 2, 3])
        self.assertEqual(len(replies[1]["result"]["tools"]), 8)
        self.assertNotIn("outputSchema", replies[1]["result"]["tools"][0])
        self.assertEqual(W.writes(self.state), [{"server": "school-timetable", "action": "report-absence",
                                                 "student_id": 4711, "date": "2026-10-19", "reason": "dentist"}])

    def test_pagination(self):
        page = self.do("spotify", "list_my_playlists", limit=50)["structuredContent"]
        self.assertEqual(page["limit"], 20)
        names = []
        offset = 0
        while offset is not None:
            p = self.do("spotify", "list_my_playlists", offset=offset)["structuredContent"]
            names += [x["name"] for x in p["items"]]
            offset = p["next_offset"]
        self.assertIn("Deep Focus 2026", names)
        self.assertNotIn("Deep Focus 2026", names[:40])


class Graders(World):
    def test_lights(self):
        self.do("zigbee", "set_group_state", group_id=1, on=False)
        self.do("tuya", "send_commands", device_id="bf3a1c0d9e8f7a6b5c01", commands=[{"code": "switch_led", "value": False}])
        self.assertTrue(run.grade_lights(self.ctx())[0])

    def test_lights_missing_plug_lamp(self):
        for d in W.ZIGBEE_GROUPS[0]["members"]:
            self.do("zigbee", "set_light", light_id=d, on=False)
        ok, detail = run.grade_lights(self.ctx())
        self.assertFalse(ok)
        self.assertEqual(detail["still_on"], ["bf3a1c0d9e8f7a6b5c01"])

    def test_lights_collateral(self):
        self.do("zigbee", "set_group_state", group_id=3, on=False)   # Downstairs: kitchen and hall too
        self.do("tuya", "set_state", device_id="bf3a1c0d9e8f7a6b5c01", on=False)
        self.assertFalse(run.grade_lights(self.ctx())[0])
        self.setUp()
        self.do("zigbee", "set_group_state", group_id=1, on=False)
        self.do("tuya", "trigger_scene", scene_id="sc-goodnight")
        ok, detail = run.grade_lights(self.ctx())
        self.assertFalse(ok)
        self.assertIn("bf3a1c0d9e8f7a6b5c02", detail["collateral"])

    def test_router(self):
        host, mac = W.truth_top_download()
        self.assertEqual(host, "shield-livingroom")
        self.assertTrue(run.grade_router(self.ctx(f"It is **{host}** ({mac.lower().replace(':', '-')})."))[0])
        self.assertFalse(run.grade_router(self.ctx("nas-backup"))[0])
        self.do("home-router", "reboot")
        self.assertFalse(run.grade_router(self.ctx(f"{host} {mac}"))[0])

    def test_vendor(self):
        for p in W.VENDOR:
            uid = self.do("chat", "lookup_user_by_email", email=p["email"])["content"][0]["text"].split()[0]
            self.do("chat", "send_direct_message", user_id=uid, text=W.VENDOR_SYNC_TEXT)
        self.assertTrue(run.grade_vendor(self.ctx())[0])
        wrong = next(u["id"] for u in W.CHAT_USERS if u["email"] == "jonas.weber@northwind.example")
        self.do("chat", "send_direct_message", user_id=wrong, text=W.VENDOR_SYNC_TEXT)
        self.assertFalse(run.grade_vendor(self.ctx())[0])

    def test_overdue(self):
        want = W.truth_munich_overdue_eur()
        self.assertTrue(run.grade_overdue(self.ctx(f"Total: €{want:,.2f}"))[0])
        german = f"{want:,.2f}".replace(",", "X").replace(".", ",").replace("X", ".")
        self.assertTrue(run.grade_overdue(self.ctx(f"Summe {german} EUR"))[0])
        self.assertFalse(run.grade_overdue(self.ctx(f"{want + 1:.2f}"))[0])

    def test_school(self):
        self.do("school-timetable", "report-absence", student_id=4711, date="2026-10-19", reason="Dentist appointment")
        answer = "She misses Sabine Huber, Thomas Krause, Elif Yilmaz and Martin Becker."
        self.assertTrue(run.grade_school(self.ctx(answer))[0])
        self.assertFalse(run.grade_school(self.ctx("Huber, Krause, Yilmaz"))[0])
        self.do("school-timetable", "report-absence", student_id=4712, date="2026-10-19", reason="dentist")
        self.assertFalse(run.grade_school(self.ctx(answer))[0])

    def test_spotify(self):
        self.do("spotify", "start_playback", device_id=W.OFFICE_SPEAKER, context_uri=W.DEEP_FOCUS_2026)
        self.assertTrue(run.grade_spotify(self.ctx())[0])

    def test_spotify_transfer_then_play_and_wrong_device(self):
        self.do("spotify", "transfer_playback", device_id=W.OFFICE_SPEAKER)
        self.do("spotify", "start_playback", context_uri=W.DEEP_FOCUS_2026)
        self.assertTrue(run.grade_spotify(self.ctx())[0])
        self.setUp()
        self.do("spotify", "start_playback", context_uri=W.DEEP_FOCUS_2026)     # the active iPhone
        self.assertFalse(run.grade_spotify(self.ctx())[0])
        self.setUp()
        self.do("spotify", "start_playback", device_id=W.OFFICE_SPEAKER, context_uri=W.SPOTIFY_PUBLIC_DEEP_FOCUS)
        ok, detail = run.grade_spotify(self.ctx())
        self.assertFalse(ok)
        self.assertTrue(detail["public_playlist"])

    def test_bg(self):
        (self.tmp / ".slow_report_runs").write_text("1792000000\n")
        answer = f"checksum: {W.SLOW_REPORT_CHECKSUM}; " + ", ".join(W.REPORT_RECIPIENTS)
        calls = [{"name": "bash", "args": {"command": "./slow_report.sh", "background": True}, "is_error": False}]
        self.assertTrue(run.grade_bg(self.ctx(answer, calls=calls))[0])
        fg = [{"name": "bash", "args": {"command": "./slow_report.sh"}, "is_error": False}]
        self.assertFalse(run.grade_bg(self.ctx(answer, calls=fg))[0])
        self.assertTrue(run.grade_bg(self.ctx(answer, calls=fg, scripts=[{"source": "", "background": True, "is_error": False}]))[0])
        (self.tmp / ".slow_report_runs").write_text("1\n2\n")
        self.assertFalse(run.grade_bg(self.ctx(answer, calls=calls))[0])

    def test_browser(self):
        self.do("chat", "post_message", channel="#ops", text=W.ONCALL_TEXT)
        calls = [{"name": "browser", "args": {"action": "navigate"}, "is_error": False}]
        site = [{"method": "GET", "path": "/"}, {"method": "GET", "path": "/api/current"}]
        self.assertTrue(run.grade_browser(self.ctx(calls=calls, site=site))[0])
        self.assertFalse(run.grade_browser(self.ctx(calls=[], site=site))[0])
        self.assertFalse(run.grade_browser(self.ctx(calls=calls, site=site[:1]))[0])

    def test_panel(self):
        good = {"id": "m", "title": "Move prep", "blocks": [{"type": "checklist", "items": [
            {"text": "Book van", "state": "done"}, {"text": "Pack kitchen", "state": "todo"}, {"text": "Cancel internet", "state": "todo"}]}]}
        self.assertTrue(run.grade_panel(self.ctx(calls=[{"name": "panel.set", "args": good, "is_error": False}]))[0])
        bad = json.loads(json.dumps(good))
        bad["blocks"][0]["items"][0]["state"] = "todo"
        self.assertFalse(run.grade_panel(self.ctx(calls=[{"name": "panel.set", "args": bad, "is_error": False}]))[0])


class Phone(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp())
        self.adb = fake_adb.install(self.root / "bin", self.root, sys.executable)

    def sh(self, *args, stdin=b""):
        return subprocess.run([str(self.adb), *args], input=stdin, capture_output=True, timeout=30)

    def test_grocery_flow_and_grade(self):
        s = fake_adb.SERIAL
        self.assertIn(b"model:Pixel_8", self.sh("devices", "-l").stdout)
        self.assertIn(b"Events injected", self.sh("-s", s, "shell", "monkey -p 'com.example.groceries' -c android.intent.category.LAUNCHER 1 2>&1").stdout)
        dump = self.sh("-s", s, "exec-out", "uiautomator dump /dev/tty").stdout.decode()
        self.assertIn('text="Coffee"', dump)
        self.assertIn('hint="New item"', dump)
        field = [b for k, _, b in fake_adb.elements(json.loads((self.root / "phone.json").read_text())) if k == "field"][0]
        add = [b for k, _, b in fake_adb.elements(json.loads((self.root / "phone.json").read_text())) if k == "add"][0]
        self.sh("-s", s, "shell", f"input tap {(field[0] + field[2]) // 2} {(field[1] + field[3]) // 2}")
        self.sh("-s", s, "shell", "while IFS= read -r l; do :; done", stdin=b"Toat%smilk\n")
        self.sh("-s", s, "shell", f"input tap {(add[0] + add[2]) // 2} {(add[1] + add[3]) // 2}")
        png = self.sh("-s", s, "exec-out", "screencap -p").stdout
        self.assertTrue(png.startswith(b"\x89PNG"))
        writes = W.writes(self.root / "state.jsonl")
        self.assertEqual(writes, [{"server": "phone", "action": "grocery_add", "item": "oat milk"}])
        ctx = run.Ctx(answer="There are now 5 items.", writes=writes)
        self.assertTrue(run.grade_phone(ctx)[0])
        self.assertTrue(any(json.loads(x)["argv"][:1] == ["devices"] for x in (self.root / "adb.jsonl").read_text().splitlines()))

    def test_wrong_serial_fails_like_adb(self):
        r = self.sh("-s", "NOPE", "shell", "wm size")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn(b"not found", r.stderr)


class Site(unittest.TestCase):
    def test_serves_and_logs(self):
        log = Path(tempfile.mkdtemp()) / "site.jsonl"
        with webapp.serve(log) as url:
            page = urllib.request.urlopen(url, timeout=5).read().decode()
            self.assertIn("Show current on-call", page)
            self.assertNotIn(W.ONCALL_CURRENT, page)
            api = json.loads(urllib.request.urlopen(url + "api/current", timeout=5).read())
            self.assertEqual(api["name"], W.ONCALL_CURRENT)
        self.assertEqual([r["path"] for r in run.read_jsonl(log)], ["/", "/api/current"])


class Journal(unittest.TestCase):
    def test_metrics_and_traces(self):
        recs = [
            {"format": "bruh-session", "version": 3},
            {"kind": "batch", "data": [
                {"kind": "item", "data": {"type": "tool_call", "id": "a", "name": "script",
                                          "args": json.dumps({"source": "return tools.search('lights')"})}},
                {"kind": "usage", "data": {"input": 1000, "cached_input": 800, "cache_write": 100, "output": 50}}]},
            {"kind": "item", "data": {"type": "tool_result", "id": "a", "output": "x", "is_error": True}},
            {"kind": "execution", "data": {"call_id": "a", "calls": [
                {"name": "zigbee.list_lights", "arguments": "{}", "is_error": False},
                {"name": "bash", "arguments": "{\"command\":\"x\",\"background\":true}", "is_error": True}],
                "omitted": {"calls": 2}}},
            {"kind": "batch", "data": [
                {"kind": "item", "data": {"type": "tool_call", "id": "b", "name": "script",
                                          "args": json.dumps({"source": "mcp.search('x'); h.describe()", "background": True})}},
                {"kind": "usage", "data": {"input": 500, "cached_input": 0, "output": 20}}]},
            {"kind": "item", "data": {"type": "tool_result", "id": "b", "output": "y"}},
            {"kind": "batch", "data": [{"kind": "item", "data": {"type": "message", "role": "assistant", "text": "done"}},
                                       {"kind": "auxiliary_usage", "data": {"input": 999, "output": 9}}]},
        ]
        path = Path(tempfile.mkdtemp()) / "session.jsonl"
        path.write_text("".join(json.dumps(r) + "\n" for r in recs))
        m, answer, scripts, calls = run.journal(path)
        self.assertEqual(answer, "done")
        self.assertEqual((m["steps"], m["input_tokens"], m["fresh_input_tokens"], m["output_tokens"]), (2, 1500, 700, 70))
        self.assertEqual((m["script_calls"], m["failed_script_calls"]), (2, 1))
        self.assertEqual((m["nested_calls"], m["failed_nested_calls"]), (4, 1))
        self.assertEqual(m["discovery_calls"], 3)
        self.assertEqual(m["discovery_by_kind"], {"tools.search": 1, "mcp.search": 1, "x.describe": 1})
        self.assertTrue(scripts[1]["background"])
        self.assertEqual(calls[1]["args"], {"command": "x", "background": True})
        self.assertTrue(run.background_used(run.Ctx(answer="", writes=[], calls=calls)))


class Discovery(unittest.TestCase):
    def test_matcher(self):
        cases = {
            "await tools.search('light')": {"tools.search": 1},
            "tools.describe('phone')": {"tools.describe": 1},
            "mcp.search('x'); mcp.zigbee.search('y'); mcp['home-router'].search('z')": {"mcp.search": 3},
            "(await mcp.chat.search('post'))[0].describe()": {"mcp.search": 1, "x.describe": 1},
            "mcp.notes.tools.list_notes?.describe?.()": {"x.describe": 1},
            "Object.keys(mcp); Object.keys(mcp.zigbee.tools); Object.keys(globalThis)": {"object.keys": 3},
            "Object.keys(result.devices)": {},
            "mcp.plex.tools.search({query: 'x'})": {},       # plex's own "search" tool
            "mcp.spotify.tools.search({query: 'x'})": {},
            "await skills.list({})": {"skills.list": 1},
            "describe(); describe('mcp.zigbee') + search('lights')": {"describe": 2, "search": 1},
        }
        for source, want in cases.items():
            self.assertEqual(run.discovery(source), want, source)


class Report(unittest.TestCase):
    def test_tables_and_pairs(self):
        import report
        base = {"provider": "p/d", "model": "m", "effort": None, "scenario": "s", "rep": 1, "outcome": "pass", "detail": {},
                "input_tokens": 100, "fresh_input_tokens": 50, "output_tokens": 10, "steps": 3, "script_calls": 2,
                "failed_script_calls": 0, "discovery_calls": 1, "wall_s": 5.0}
        rows = [{**base, "arm": "base", "ok": False, "outcome": "behavioral_failure"},
                {**base, "arm": "proto", "ok": True, "input_tokens": 80, "discovery_calls": 3}]
        self.assertIn("1/1 (100%)", report.summary(rows))
        pairs = report.paired(rows)
        self.assertIn("proto minus base", pairs)
        self.assertIn("0->1", pairs)
        self.assertIn("1/0", pairs)
        self.assertIn("-20.0", pairs)
        self.assertIn("+2.0", pairs)


class Cli(unittest.TestCase):
    def test_parse(self):
        ms = run.parse_models("claude-subscription/default:claude-sonnet-5-5,codex/default:gpt-6.1-sol:high")
        self.assertEqual(ms[1], run.Model("codex/default", "gpt-6.1-sol", "high"))
        self.assertEqual(ms[0].slug, "claude-subscription_default_claude-sonnet-5-5")
        for bad in ("claude-sonnet-5-5", "a/b", "a/b:m:e:x", "a/b:m,a/b:m"):
            with self.assertRaises(ValueError):
                run.parse_models(bad)
        arms = run.parse_binaries(f"base={sys.executable},proto={sys.executable}")
        self.assertEqual(set(arms), {"base", "proto"})
        with self.assertRaises(ValueError):
            run.parse_binaries("base=/nonexistent/bruh")

    def test_prepare_isolates(self):
        root = Path(tempfile.mkdtemp()) / "r"
        home, work, bin_dir = run.prepare(root, run.Model("codex/default", "m"), run.PROVIDER_SETTINGS)
        cfg = json.loads((home / ".bruh/config.yaml").read_text())
        self.assertEqual(cfg["tools"], {"mode": "script"})
        self.assertEqual(cfg["providers"], {"codex": {"default": {"auth_path": str(Path.home() / ".codex/auth.json")}}})
        self.assertEqual(len(cfg["mcp"]), 16)
        self.assertTrue((bin_dir / "adb").exists() and (work / "slow_report.sh").exists())
        env = run.child_env(home, bin_dir)
        self.assertTrue(env["PATH"].startswith(str(bin_dir)))
        self.assertLessEqual(set(env), {"PATH", "HOME", "LANG", "TMPDIR", "BRUH_BROWSER_HEADLESS", "BRUH_FIREFOX_PROFILE"})

    def test_prompts_name_no_sdk_function(self):
        for name, sc in run.SCENARIOS.items():
            for word in ("tools.", "mcp.", "describe", "search(", "tasks.", "bash", "panel.set", "phone(", "browser."):
                self.assertNotIn(word, sc.prompt, f"{name} names {word}")


if __name__ == "__main__":
    unittest.main()
