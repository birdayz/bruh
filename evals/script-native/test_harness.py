import contextlib
import io
import json
import subprocess
import sys
import tempfile
import unittest
import urllib.parse
import urllib.request
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import incident_site
import mcp_servers
import run


class ScriptNativeEvalHarnessTests(unittest.TestCase):
    def test_child_environments_carry_only_the_selected_credential(self):
        parent = {"PATH": "/usr/bin", "HOME": "/home/operator", "ANTHROPIC_API_KEY": "selected-key",
                  "OPENAI_API_KEY": "canary-other-provider", "GH_TOKEN": "canary-token",
                  "SSH_AUTH_SOCK": "/tmp/canary.sock", "CANARY_SECRET": "canary-secret"}
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(run.os.environ, parent, clear=True):
            home, root = Path(tmp) / "home", Path(tmp)
            for env in (run.claude_env(home, root),
                        run.child_env(home, root, run.provider_credentials({"type": "anthropic", "name": "default"}))):
                self.assertEqual(env["ANTHROPIC_API_KEY"], "selected-key")
                self.assertEqual(env["HOME"], str(home))
                self.assertEqual(env["PATH"], "/usr/bin")
                for name in ("OPENAI_API_KEY", "GH_TOKEN", "SSH_AUTH_SOCK", "CANARY_SECRET"):
                    self.assertNotIn(name, env)
                self.assertNotIn("canary", json.dumps(env))

    def test_custom_launch_keeps_tool_mode_and_fixture_servers(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            settings = root / "settings.json"
            binary = root / "custom-bruh"
            settings.write_text('{"fixture":"explicit"}')
            args = ["run.py", "--binary", str(binary), "--out", str(root / "results"),
                    "--modes", "script", "--tasks", "codebase", "--reps", "1", "--keep-homes",
                    "--provider", "Custom_2/default", "--provider-settings", str(settings),
                    "--provider-env", "CUSTOM_TOKEN"]
            with mock.patch.object(run.subprocess, "Popen") as launch, mock.patch.object(sys, "argv", args), \
                    mock.patch.dict(run.os.environ, {"CUSTOM_TOKEN": "key", "ANTHROPIC_API_KEY": "canary"}), \
                    contextlib.redirect_stdout(io.StringIO()):
                launch.return_value.communicate.return_value = "", "offline test"
                launch.return_value.returncode = 1
                run.main()
            command = launch.call_args.args[0]
            self.assertEqual(command[0], str(binary))
            self.assertEqual(command[command.index("--provider") + 1], "Custom_2/default")
            env = launch.call_args.kwargs["env"]
            self.assertEqual(env["CUSTOM_TOKEN"], "key")
            self.assertNotIn("ANTHROPIC_API_KEY", env)
            cfg = json.loads((Path(env["HOME"]) / ".bruh/config.yaml").read_text())
            self.assertEqual(cfg["providers"], {"Custom_2": {"default": {"fixture": "explicit"}}})
            self.assertEqual(cfg["tools"], {"mode": "script"})
            self.assertEqual(set(cfg["mcp"]["servers"]), {"price-catalog", "order-hub"})

    def test_buggy_billing_fails_then_reference_fix_passes_and_matches_audit(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            work = root / "work"
            orig = run.setup_workspace("codebase", work)
            bad = subprocess.run(
                [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests", "-q"],
                cwd=work,
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(bad.returncode, 0)

            (work / "billing/discounts.py").write_text(
                "def round_half_up_pct(amount_cents: int, pct: int) -> int:\n"
                "    return (amount_cents * pct + 50) // 100\n\n"
                "def apply_coupons(subtotal_cents: int, pct_coupons: list[int]) -> int:\n"
                "    bal = subtotal_cents\n"
                "    for pct in pct_coupons:\n"
                "        bal = max(0, bal - round_half_up_pct(bal, pct))\n"
                "    return bal\n",
                encoding="utf-8",
            )
            (work / "billing/invoice.py").write_text(
                run.BILLING_INVOICE_BUGGY.replace(
                    "vat = (discounted * vat_pct + 50) // 100",
                    "vat = 0 if customer.tax_exempt else (discounted * vat_pct + 50) // 100",
                ),
                encoding="utf-8",
            )
            run.write_json(work / "audit.json", run.EXPECTED_AUDIT)
            ok, checks = run.grade_task(
                "codebase", root, orig, {"calls": [], "loaded_skills": [], "answer": "2555"}, [],
                {"type": "anthropic", "name": "default"}, "m", "low",
            )
            self.assertTrue(ok, checks)

    def test_hyphenated_mcp_fixtures_compute_expected_quote(self):
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "mcp.jsonl"
            orders = []
            cursor = "0"
            while cursor is not None:
                inp = io.StringIO(json.dumps({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "list-orders", "arguments": {"cursor": cursor}},
                }) + "\n")
                out = io.StringIO()
                mcp_servers.serve("order-hub", inp, out, state)
                page = json.loads(json.loads(out.getvalue())["result"]["content"][0]["text"])
                orders.extend(page["orders"])
                cursor = page["next_cursor"]
            prices = mcp_servers.handle_call("price-catalog", "lookup-sku-prices", {})["unit_usd_cents"]
            fx = mcp_servers.handle_call("price-catalog", "get-fx-rates", {})["eur_milli_rate"]
            nrw = [o for o in orders if o["region"] == "DE-NRW" and o["status"] == "pending"]
            total_eur = sum(
                sum(prices[i["sku"]] * i["qty"] for i in o["items"]) * fx // 1000
                for o in nrw
            )
            self.assertEqual(sorted(o["id"] for o in nrw), mcp_servers.EXPECTED_QUOTE["order_ids"])
            self.assertEqual(total_eur, mcp_servers.EXPECTED_QUOTE["total_eur_cents"])

    def test_incident_site_serves_and_records_submission(self):
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "inc.jsonl"
            with incident_site.serve_incident_app(state) as url:
                data = urllib.parse.urlencode(incident_site.EXPECTED_INCIDENT).encode("utf-8")
                req = urllib.request.Request(url + "submit", data=data, method="POST")
                with urllib.request.urlopen(req, timeout=5) as resp:
                    html = resp.read().decode("utf-8")
                self.assertIn(incident_site.CONFIRMATION_CODE, html)
            self.assertEqual(run.state_records(state), [incident_site.EXPECTED_INCIDENT])


if __name__ == "__main__":
    unittest.main()
