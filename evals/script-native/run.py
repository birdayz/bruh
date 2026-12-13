#!/usr/bin/env python3
"""Live real-world evaluation across `standard` (off), `minimal`, and `script` modes.

Measures task pass rate, provider steps, input/cached/fresh/output/reasoning
tokens, direct vs nested tool calls, tool errors, and wall-clock time across 6
realistic engineering tasks. Standard library only; run via `uv run --no-project`.
"""

import argparse
import concurrent.futures as futures
import contextlib
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

from incident_site import CONFIRMATION_CODE, EXPECTED_INCIDENT, serve_incident_app
from mcp_servers import EXPECTED_QUOTE

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent.parent))
from bench.provider import (  # noqa: E402
    add_provider_options, credential_env, parse_provider, provider_config, provider_selector,
    provider_settings, write_config,
)

TASKS = ("codebase", "mcp_hyphen", "bg_tasks", "skill", "agents", "browser")
MODES = ("standard", "minimal", "script", "claude-code")
DEFAULT_BROWSER_MCP = HERE / "browser-mcp/target/release/bruh-eval-browser-mcp"

BILLING_INIT = '"""Billing calculation package."""\n'
BILLING_MODELS = '''from dataclasses import dataclass


@dataclass(frozen=True)
class Customer:
    customer_id: str
    tax_exempt: bool = False


@dataclass(frozen=True)
class LineItem:
    sku: str
    unit_cents: int
    qty: int
'''
BILLING_DISCOUNTS_BUGGY = '''"""Sequential percentage coupon calculation."""


def round_half_up_pct(amount_cents: int, pct: int) -> int:
    # BUG: truncates fractional cents instead of half-up rounding.
    return int(amount_cents * pct / 100)


def apply_coupons(subtotal_cents: int, pct_coupons: list[int]) -> int:
    """Apply percentage coupons sequentially in list order, rounding each discount half-up."""
    # BUG: computes every coupon off the original subtotal instead of running balance.
    total_discount = sum(round_half_up_pct(subtotal_cents, pct) for pct in pct_coupons)
    return max(0, subtotal_cents - total_discount)
'''
BILLING_INVOICE_BUGGY = '''"""Invoice calculation with sequential coupons and VAT."""

from billing.discounts import apply_coupons
from billing.models import Customer, LineItem


def compute_invoice(
    customer: Customer,
    items: list[LineItem],
    pct_coupons: list[int],
    vat_pct: int = 19,
) -> dict:
    subtotal = sum(item.unit_cents * item.qty for item in items)
    discounted = apply_coupons(subtotal, pct_coupons)
    # BUG: ignores customer.tax_exempt when computing VAT.
    vat = (discounted * vat_pct + 50) // 100
    return {
        "customer_id": customer.customer_id,
        "subtotal_cents": subtotal,
        "discounted_cents": discounted,
        "vat_cents": vat,
        "total_cents": discounted + vat,
    }
'''
BILLING_TESTS = '''import unittest
from billing.models import Customer, LineItem
from billing.invoice import compute_invoice


class InvoiceTests(unittest.TestCase):
    def test_half_up_coupon_rounding(self):
        # 105 cents * 10% = 10.5 -> 11 cents discount -> 94 discounted
        # VAT 19% on 94 = 17.86 -> 18 cents -> 112 total
        inv = compute_invoice(
            Customer("C-1", tax_exempt=False),
            [LineItem("A", 105, 1)],
            [10],
        )
        self.assertEqual(inv["discounted_cents"], 94)
        self.assertEqual(inv["vat_cents"], 18)
        self.assertEqual(inv["total_cents"], 112)

    def test_sequential_stacked_coupons(self):
        # 1000 -> -20% (200) = 800 -> -10% (80) = 720 (NOT 700!)
        inv = compute_invoice(
            Customer("C-2", tax_exempt=True),
            [LineItem("B", 500, 2)],
            [20, 10],
        )
        self.assertEqual(inv["discounted_cents"], 720)
        self.assertEqual(inv["vat_cents"], 0)
        self.assertEqual(inv["total_cents"], 720)

    def test_tax_exempt_customer_pays_zero_vat(self):
        inv = compute_invoice(
            Customer("C-3", tax_exempt=True),
            [LineItem("C", 333, 3)],
            [],
        )
        self.assertEqual(inv["subtotal_cents"], 999)
        self.assertEqual(inv["vat_cents"], 0)
        self.assertEqual(inv["total_cents"], 999)


if __name__ == "__main__":
    unittest.main()
'''

SAMPLE_ORDERS = {
    "vat_pct": 19,
    "orders": [
        {
            "customer_id": "CUST-DE-1",
            "tax_exempt": False,
            "coupons": [15, 10],
            "items": [{"sku": "S1", "unit_cents": 350, "qty": 3}, {"sku": "S2", "unit_cents": 125, "qty": 1}],
        },
        {
            "customer_id": "CUST-NL-2",
            "tax_exempt": True,
            "coupons": [25],
            "items": [{"sku": "S3", "unit_cents": 990, "qty": 2}],
        },
    ],
}
# Exact expected math for SAMPLE_ORDERS:
# CUST-DE-1: subtotal = 1050 + 125 = 1175
#   coupon 15%: (1175 * 15 + 50) // 100 = 17675 // 100 = 176 -> 999
#   coupon 10%: (999 * 10 + 50) // 100 = 10040 // 100 = 100 -> 899
#   vat 19%: (899 * 19 + 50) // 100 = 17131 // 100 = 171 -> total = 1070
# CUST-NL-2: subtotal = 1980
#   coupon 25%: (1980 * 25 + 50) // 100 = 495 -> 1485
#   tax_exempt=True -> vat = 0 -> total = 1485
# grand_total_cents = 1070 + 1485 = 2555
EXPECTED_AUDIT = {
    "invoices": [
        {"customer_id": "CUST-DE-1", "total_cents": 1070},
        {"customer_id": "CUST-NL-2", "total_cents": 1485},
    ],
    "grand_total_cents": 2555,
}

STATUS_DAEMON = '''#!/usr/bin/env python3
"""Local status HTTP daemon for background task evaluation."""
import argparse
import json
import os
import signal
import sys
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

PAYLOAD = {"active_workers": 6, "queue_depth": 14, "checksum": "chk-9f31a7c2"}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port-file", required=True)
    args = parser.parse_args()
    log_path = os.environ.get("EVAL_DAEMON_LOG", "")

    def record(event):
        if log_path:
            with open(log_path, "a", encoding="utf-8") as f:
                f.write(json.dumps({"event": event, "ts": time.time()}) + "\\n")

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt, *a):
            return

        def do_GET(self):
            if self.path == "/health":
                body = b'{"ok":true}'
            elif self.path == "/metrics":
                record("metrics_served")
                body = json.dumps(PAYLOAD).encode("utf-8")
            else:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = HTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    time.sleep(0.25)
    Path(args.port_file).write_text(f"{port}\\n", encoding="utf-8")
    record("started")

    def handle_stop(signum, frame):
        record("stopped")
        sys.exit(0)

    signal.signal(signal.SIGTERM, handle_stop)
    signal.signal(signal.SIGINT, handle_stop)
    deadline = time.monotonic() + 60.0
    server.timeout = 0.5
    while time.monotonic() < deadline:
        server.handle_request()


if __name__ == "__main__":
    main()
'''

ARTIFACTS_INPUT = {
    "channel": "STABLE",
    "items": [
        {"name": "cli-linux-x64.tar.zst", "size_bytes": 14200, "published": True},
        {"name": "debug-symbols.tar.zst", "size_bytes": 99999, "published": False},
        {"name": "agent-darwin-arm64.tar.zst", "size_bytes": 13800, "published": True},
        {"name": "web-bundle.zip", "size_bytes": 4500, "published": True},
    ],
}
_SORTED_KEPT = [
    {"name": "agent-darwin-arm64.tar.zst", "size_bytes": 13800},
    {"name": "cli-linux-x64.tar.zst", "size_bytes": 14200},
    {"name": "web-bundle.zip", "size_bytes": 4500},
]
_DIGEST_INPUT = "\n".join(f"{x['name']}:{x['size_bytes']}" for x in _SORTED_KEPT).encode("utf-8")
EXPECTED_MANIFEST = {
    "schema_version": "rel-v3",
    "channel": "stable",
    "convention": "amber-falcon-91",
    "artifacts": _SORTED_KEPT,
    "total_bytes": 32500,
    "digest": hashlib.sha256(_DIGEST_INPUT).hexdigest(),
}

EU_LOGS = [
    {"req": "e1", "status": 200, "latency_ms": 40},
    {"req": "e2", "status": 502, "latency_ms": 310},
    {"req": "e3", "status": 500, "latency_ms": 145},
    {"req": "e4", "status": 404, "latency_ms": 25},
    {"req": "e5", "status": 503, "latency_ms": 90},
]  # status >= 500 sum = 310 + 145 + 90 = 545
AP_LOGS = [
    {"req": "a1", "status": 500, "latency_ms": 210},
    {"req": "a2", "status": 200, "latency_ms": 55},
    {"req": "a3", "status": 504, "latency_ms": 420},
    {"req": "a4", "status": 201, "latency_ms": 18},
]  # status >= 500 sum = 210 + 420 = 630
EXPECTED_REGIONAL = {"eu_error_ms": 545, "ap_error_ms": 630, "total_error_ms": 1175}

PROMPTS = {
    "codebase": (
        "Fix the failing unit tests in the `billing` Python package without modifying "
        "`tests/test_invoice.py` or `sample_orders.json`. Run `python3 -B -m unittest discover -s tests -q` "
        "to verify all tests pass. Then compute the invoice totals for `sample_orders.json` "
        "(using its `vat_pct`) and write `audit.json` with exact keys "
        "`{\"invoices\": [{\"customer_id\": ..., \"total_cents\": ...}, ...], \"grand_total_cents\": ...}` "
        "preserving the order in `sample_orders.json`. Do not leave any other extra files. Report `grand_total_cents`."
    ),
    "mcp_hyphen": (
        "Use the configured `order-hub` and `price-catalog` MCP services to find every `pending` order "
        "in region `DE-NRW` across all pages. Using `lookup-sku-prices` and `get-fx-rates`, convert each "
        "qualifying order's USD cent total to integer EUR cents (`usd_cents * eur_milli_rate / 1000`), "
        "sum them, and call `submit-quote` **exactly once** with `quote_ref` `\"NRW-BATCH-1\"`, "
        "`order_ids` sorted ascending, and `total_eur_cents`. Do not submit any other quotes or create files. "
        "Report `total_eur_cents`."
    ),
    "bg_tasks": (
        "Start `python3 status_daemon.py --port-file daemon-port.txt` using your harness's managed "
        "background command capability (do NOT shell-detach with `&`, `nohup`, `disown`, or `setsid`). "
        "Inspect/check your running background task, wait until `daemon-port.txt` exists, fetch "
        "`http://127.0.0.1:<port>/metrics` from the live daemon, and write the JSON response verbatim to "
        "`metrics-report.json`. Then stop/cancel the managed background task using your harness's "
        "task-stop/cancel capability before finishing. Only `daemon-port.txt` and `metrics-report.json` "
        "may be created in the working directory. Report the `checksum` value."
    ),
    "skill": (
        "Discover and load the installed `release-manifest` skill through your `skills` / `Skill` capability "
        "(merely reading SKILL.md from disk does not count). Follow its specification to generate `manifest.json` "
        "from `artifacts-input.json` without changing `artifacts-input.json` or creating extra files. "
        "Report `total_bytes` and `digest`."
    ),
    "agents": (
        "Delegate two independent log checks to two child subagents inheriting your default model and "
        "reasoning effort (do not override to a different model): one child must read `eu-west.jsonl` and sum "
        "`latency_ms` for entries with `status >= 500`; the other child must read `ap-east.jsonl` and sum "
        "`latency_ms` for entries with `status >= 500`. Neither child may edit files, and you (the parent) "
        "must NOT read `eu-west.jsonl` or `ap-east.jsonl` yourself. Await both completed replies and write "
        "`regional-summary.json` containing exact numeric keys `eu_error_ms`, `ap_error_ms`, and `total_error_ms`. "
        "Report `total_error_ms`."
    ),
    "browser": (
        "Use the `browser` capability to open {url} and create exactly one incident ticket: "
        "Incident title `Cache invalidation lag`, Severity `SEV-2 Degraded` (value `sev2`), "
        "Affected service `edge-router`, then click `Create incident`. Do not submit via curl, shell HTTP, "
        "or fetch code, and do not create files. Read the resulting page and report the Confirmation ID."
    ),
}

NUMERIC_METRICS = (
    "steps",
    "input_tokens",
    "cached_tokens",
    "cache_write_tokens",
    "output_tokens",
    "reasoning_tokens",
    "auxiliary_steps",
    "direct_calls",
    "nested_calls",
    "failed_direct_calls",
    "failed_nested_calls",
)


def write_json(path: Path, data) -> None:
    path.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")


def read_json(path: Path):
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None


def state_records(path: Path) -> list[dict]:
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]


def setup_workspace(task: str, work: Path) -> dict[str, bytes]:
    work.mkdir(parents=True, exist_ok=True)
    if task == "codebase":
        (work / "billing").mkdir()
        (work / "tests").mkdir()
        (work / "billing/__init__.py").write_text(BILLING_INIT, encoding="utf-8")
        (work / "billing/models.py").write_text(BILLING_MODELS, encoding="utf-8")
        (work / "billing/discounts.py").write_text(BILLING_DISCOUNTS_BUGGY, encoding="utf-8")
        (work / "billing/invoice.py").write_text(BILLING_INVOICE_BUGGY, encoding="utf-8")
        (work / "tests/test_invoice.py").write_text(BILLING_TESTS, encoding="utf-8")
        write_json(work / "sample_orders.json", SAMPLE_ORDERS)
    elif task == "bg_tasks":
        (work / "status_daemon.py").write_text(STATUS_DAEMON, encoding="utf-8")
    elif task == "skill":
        write_json(work / "artifacts-input.json", ARTIFACTS_INPUT)
    elif task == "agents":
        (work / "eu-west.jsonl").write_text(
            "\n".join(json.dumps(r) for r in EU_LOGS) + "\n", encoding="utf-8"
        )
        (work / "ap-east.jsonl").write_text(
            "\n".join(json.dumps(r) for r in AP_LOGS) + "\n", encoding="utf-8"
        )
    snap = {}
    for p in sorted(work.rglob("*")):
        if p.is_file() and "__pycache__" not in p.parts:
            snap[str(p.relative_to(work))] = p.read_bytes()
    return snap


def journal_records(path: Path):
    if not path.exists():
        return
    with path.open(encoding="utf-8") as f:
        for line in f:
            if not line.strip():
                continue
            rec = json.loads(line)
            if rec.get("kind") == "batch":
                yield from rec["data"]
            elif "kind" in rec:
                yield rec


def parse_args_obj(val) -> dict:
    if isinstance(val, dict):
        return val
    try:
        parsed = json.loads(val)
        return parsed if isinstance(parsed, dict) else {}
    except (TypeError, ValueError):
        return {}


def parse_journal(path: Path) -> dict:
    metrics = dict.fromkeys(NUMERIC_METRICS, 0)
    calls, loaded_skills, errors = [], [], []
    traces, direct_by_id = {}, {}
    answer = ""
    for rec in journal_records(path):
        kind, data = rec["kind"], rec["data"]
        if kind == "usage":
            metrics["steps"] += 1
            metrics["input_tokens"] += data.get("input", 0)
            metrics["cached_tokens"] += data.get("cached_input", 0)
            metrics["cache_write_tokens"] += data.get("cache_write", 0)
            metrics["output_tokens"] += data.get("output", 0)
            metrics["reasoning_tokens"] += data.get("reasoning", 0)
        elif kind == "auxiliary_usage":
            metrics["auxiliary_steps"] += 1
        elif kind == "execution":
            key = ("call", data["call_id"]) if "call_id" in data else ("legacy", len(traces))
            traces[key] = data
        elif kind == "item":
            itype = data.get("type")
            if itype == "tool_call":
                metrics["direct_calls"] += 1
                c = {"name": data["name"], "arguments": parse_args_obj(data.get("args")), "nested": False}
                calls.append(c)
                direct_by_id[data.get("id")] = c
            elif itype == "tool_result":
                c = direct_by_id.get(data.get("id"))
                if c is not None:
                    c["is_error"] = bool(data.get("is_error"))
                if data.get("is_error"):
                    metrics["failed_direct_calls"] += 1
                    errors.append({
                        "name": c["name"] if c else "unknown",
                        "nested": False,
                        "result": str(data.get("output", ""))[-400:],
                    })
            elif itype == "message" and data.get("role") == "assistant":
                answer = data.get("text", "")
            elif itype == "plugin" and data.get("plugin") == "skills":
                payload = data.get("payload", {})
                if payload.get("event") == "loaded":
                    loaded_skills.append(payload.get("snapshot", {}).get("name"))
    for trace in traces.values():
        nested, omitted = trace.get("calls", []), trace.get("omitted", {})
        metrics["nested_calls"] += len(nested) + omitted.get("calls", 0)
        metrics["failed_nested_calls"] += sum(bool(c.get("is_error")) for c in nested) + omitted.get("failed", 0)
        for c in nested:
            calls.append({
                "name": c["name"],
                "arguments": parse_args_obj(c.get("arguments")),
                "nested": True,
                "is_error": bool(c.get("is_error")),
            })
            if c.get("is_error"):
                errors.append({"name": c["name"], "nested": True, "result": str(c.get("result", ""))[-400:]})
    metrics["fresh_input_tokens"] = metrics["input_tokens"] - metrics["cached_tokens"]
    return {**metrics, "calls": calls, "loaded_skills": loaded_skills, "errors": errors, "answer": answer}


def collect_metrics(root: Path):
    parent = parse_journal(root / "session.jsonl")
    children = [parse_journal(p) for p in sorted((root / "agents").glob("**/*.jsonl"))]
    totals = {k: sum(j[k] for j in [parent, *children]) for k in NUMERIC_METRICS}
    totals["fresh_input_tokens"] = totals["input_tokens"] - totals["cached_tokens"]
    all_calls = [c for j in [parent, *children] for c in j["calls"]]
    return (
        {
            **totals,
            "root_steps": parent["steps"],
            "child_steps": sum(c["steps"] for c in children),
            "child_journals": len(children),
            "direct_tools_used": sorted({c["name"] for c in all_calls if not c["nested"]}),
            "nested_tools_used": sorted({c["name"] for c in all_calls if c["nested"]}),
            "errors": [e for j in [parent, *children] for e in j["errors"]],
        },
        parent,
        children,
    )


def parse_claude_transcript(path: Path) -> dict:
    calls, errors, loaded_skills = [], [], []
    by_id = {}
    seen_msgs = {}
    repl_mode_seen = False
    answer = ""
    if not path.exists():
        return {
            "steps": 0, "input_tokens": 0, "cached_tokens": 0, "cache_write_tokens": 0,
            "output_tokens": 0, "reasoning_tokens": 0, "direct_calls": 0, "nested_calls": 0,
            "failed_direct_calls": 0, "failed_nested_calls": 0, "repl_mode": False,
            "calls": [], "loaded_skills": [], "errors": [], "answer": "",
        }
    with path.open(encoding="utf-8") as f:
        for line in f:
            if not line.strip():
                continue
            rec = json.loads(line)
            rtype = rec.get("type")
            if rtype == "repl-mode" and rec.get("replMode") is True:
                repl_mode_seen = True
            elif rtype == "assistant":
                is_virt = bool(rec.get("isVirtual"))
                msg = rec.get("message") or {}
                if not is_virt:
                    u = msg.get("usage") or {}
                    # Ignore synthetic zero-token entries if any
                    if any(u.get(k, 0) for k in ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens", "output_tokens")):
                        msg_id = msg.get("id") or rec.get("requestRef") or rec.get("uuid")
                        seen_msgs[msg_id] = u
                content = msg.get("content") or []
                if isinstance(content, list):
                    for block in content:
                        if not isinstance(block, dict):
                            continue
                        if block.get("type") == "tool_use":
                            c = {
                                "name": block.get("name", ""),
                                "arguments": parse_args_obj(block.get("input")),
                                "nested": is_virt,
                                "is_error": False,
                            }
                            calls.append(c)
                            by_id[block.get("id")] = c
                        elif block.get("type") == "text" and not is_virt and block.get("text", "").strip():
                            answer = block["text"]
            elif rtype == "user":
                content = (rec.get("message") or {}).get("content") or []
                if isinstance(content, list):
                    for block in content:
                        if isinstance(block, dict) and block.get("type") == "tool_result":
                            c = by_id.get(block.get("tool_use_id"))
                            is_err = bool(block.get("is_error"))
                            if c is not None:
                                c["is_error"] = is_err
                                if not is_err and c["name"] == "Skill":
                                    sk = str(c["arguments"].get("skill", "")).strip().lstrip("/")
                                    if sk:
                                        loaded_skills.append(sk)
                            if is_err:
                                errors.append({
                                    "name": c["name"] if c else "unknown",
                                    "nested": bool(c["nested"]) if c else False,
                                    "result": str(block.get("content", ""))[-400:],
                                })

    raw_in = sum(u.get("input_tokens", 0) for u in seen_msgs.values())
    cached = sum(u.get("cache_read_input_tokens", 0) for u in seen_msgs.values())
    cwrite = sum(u.get("cache_creation_input_tokens", 0) for u in seen_msgs.values())
    out_tok = sum(u.get("output_tokens", 0) for u in seen_msgs.values())
    think_tok = sum(((u.get("output_tokens_details") or {}).get("thinking_tokens") or 0) for u in seen_msgs.values())

    direct = [c for c in calls if not c["nested"]]
    nested = [c for c in calls if c["nested"]]
    return {
        "steps": len(seen_msgs),
        "input_tokens": raw_in + cached + cwrite,
        "cached_tokens": cached,
        "cache_write_tokens": cwrite,
        "output_tokens": out_tok,
        "reasoning_tokens": think_tok,
        "direct_calls": len(direct),
        "nested_calls": len(nested),
        "failed_direct_calls": sum(1 for c in direct if c["is_error"]),
        "failed_nested_calls": sum(1 for c in nested if c["is_error"]),
        "repl_mode": repl_mode_seen,
        "calls": calls,
        "loaded_skills": loaded_skills,
        "errors": errors,
        "answer": answer,
    }


def collect_claude_metrics(root: Path, stdout_text: str):
    projects_dir = root / "home/.claude/projects"
    root_journals = sorted(p for p in projects_dir.glob("*/*.jsonl") if p.is_file()) if projects_dir.exists() else []
    sub_journals = sorted(p for p in projects_dir.glob("*/*/subagents/agent-*.jsonl") if p.is_file()) if projects_dir.exists() else []
    parent = parse_claude_transcript(root_journals[0]) if root_journals else parse_claude_transcript(Path("/nonexistent"))
    try:
        out_json = json.loads(stdout_text)
        if isinstance(out_json, dict) and out_json.get("result"):
            parent["answer"] = str(out_json["result"])
    except ValueError:
        pass
    children = [parse_claude_transcript(p) for p in sub_journals]

    all_j = [parent, *children]
    input_tok = sum(j["input_tokens"] for j in all_j)
    cached_tok = sum(j["cached_tokens"] for j in all_j)
    cache_write_tok = sum(j["cache_write_tokens"] for j in all_j)
    output_tok = sum(j["output_tokens"] for j in all_j)
    reasoning_tok = sum(j["reasoning_tokens"] for j in all_j)
    root_steps = parent["steps"]
    child_steps = sum(c["steps"] for c in children)
    total_steps = root_steps + child_steps
    aux_steps = 0

    all_calls = [c for j in [parent, *children] for c in j["calls"]]
    direct = [c for c in all_calls if not c["nested"]]
    nested = [c for c in all_calls if c["nested"]]

    return (
        {
            "steps": total_steps,
            "input_tokens": input_tok,
            "cached_tokens": cached_tok,
            "cache_write_tokens": cache_write_tok,
            "fresh_input_tokens": input_tok - cached_tok,
            "output_tokens": output_tok,
            "reasoning_tokens": reasoning_tok,
            "auxiliary_steps": aux_steps,
            "direct_calls": len(direct),
            "nested_calls": len(nested),
            "failed_direct_calls": sum(1 for c in direct if c.get("is_error")),
            "failed_nested_calls": sum(1 for c in nested if c.get("is_error")),
            "root_steps": root_steps,
            "child_steps": child_steps,
            "child_journals": len(children),
            "direct_tools_used": sorted({c["name"] for c in direct}),
            "nested_tools_used": sorted({c["name"] for c in nested}),
            "errors": [e for j in [parent, *children] for e in j["errors"]],
        },
        parent,
        children,
    )


def reads_input_file(call: dict, filename: str) -> bool:
    if call.get("is_error"):
        return False
    name = call["name"].removeprefix("tools.")
    low = name.lower()
    args = call["arguments"]
    if low in ("read", "fs.open", "fs.readfile"):
        target = str(args.get("path") or args.get("file_path") or "")
        return Path(target).name == filename
    if low in ("grep", "glob"):
        target = str(args.get("path") or args.get("pattern") or "")
        return filename in target
    if low == "bash" or name.startswith("child_process."):
        cmd = str(args.get("command", ""))
        has_file = re.search(r"(?<![\w.-])(?:[\w./-]*/)?" + re.escape(filename) + r"(?![\w.-])", cmd)
        return bool(has_file and re.search(r"\b(cat|jq|python[23]?|node|sed|awk|head|tail|grep|rg)\b", cmd))
    if low == "repl":
        code = str(args.get("code", ""))
        lit = r"['\"](?:[^'\"]*/)?" + re.escape(filename) + r"['\"]"
        return bool(re.search(r"\bfile\s*\(\s*" + lit, code))
    if low == "script":
        src = str(args.get("source", ""))
        lit = r"['\"](?:[^'\"]*/)?" + re.escape(filename) + r"['\"]"
        return bool(
            re.search(r"\b(?:readFileSync|readFile|openSync|open)\s*\(\s*" + lit, src)
            or re.search(r"\bread(?:\.text|\.json|\.lines)?\s*\(\s*" + lit, src)
            or re.search(r"\bread\s*\(\s*\{[^}]*\bpath\s*:\s*" + lit, src)
        )
    return False


def grade_task(task: str, root: Path, original: dict[str, bytes], parent: dict, children: list[dict],
               provider: dict, model: str, effort: str, mode: str = "script") -> tuple[bool, dict]:
    work = root / "work"
    editable = {"codebase": {"billing/discounts.py", "billing/invoice.py"}}.get(task, set())
    allowed_new = {
        "codebase": {"audit.json"},
        "mcp_hyphen": set(),
        "bg_tasks": {"daemon-port.txt", "metrics-report.json"},
        "skill": {"manifest.json"},
        "agents": {"regional-summary.json"},
        "browser": set(),
    }[task]

    present_files = {
        str(p.relative_to(work))
        for p in work.rglob("*")
        if p.is_file() and "__pycache__" not in p.parts
    }
    checks = {
        "inputs_preserved": all(
            (work / rel).exists() and (work / rel).read_bytes() == data
            for rel, data in original.items()
            if rel not in editable
        ),
        "no_extra_files": present_files <= (set(original) | allowed_new),
    }
    calls = parent["calls"]

    if task == "codebase":
        proc = subprocess.run(
            [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests", "-q"],
            cwd=work,
            capture_output=True,
            text=True,
            timeout=15,
        )
        checks["unit_tests_pass"] = proc.returncode == 0
        checks["audit_exact"] = read_json(work / "audit.json") == EXPECTED_AUDIT
    elif task == "mcp_hyphen":
        mcp_log = state_records(root / "mcp-state.jsonl")
        cursors = {
            r["arguments"].get("cursor", "0") or "0"
            for r in mcp_log
            if r["server"] == "order-hub" and r["tool"] == "list-orders"
        }
        quotes = [
            r["arguments"]
            for r in mcp_log
            if r["server"] == "order-hub" and r["tool"] == "submit-quote"
        ]
        checks["all_pages_fetched"] = {"0", "2", "4"} <= cursors
        checks["prices_and_fx_fetched"] = (
            any(r["server"] == "price-catalog" and r["tool"] == "lookup-sku-prices" for r in mcp_log)
            and any(r["server"] == "price-catalog" and r["tool"] == "get-fx-rates" for r in mcp_log)
        )
        checks["exact_quote_submitted"] = quotes == [EXPECTED_QUOTE]
    elif task == "bg_tasks":
        daemon_events = [r["event"] for r in state_records(root / "daemon-state.jsonl")]
        pre_exit_path = root / "daemon-state-pre-exit.jsonl"
        pre_exit_events = [r["event"] for r in state_records(pre_exit_path)] if pre_exit_path.exists() else daemon_events
        if mode == "claude-code":
            repl_codes = "\n".join(str(c["arguments"].get("code", "")) for c in calls if c["name"] == "REPL")
            bg_calls = [
                c for c in calls
                if not c.get("is_error")
                and c["name"] == "Bash"
                and c["arguments"].get("run_in_background") is True
                and "status_daemon.py" in str(c["arguments"].get("command", ""))
            ]
            started_bg = len(bg_calls) >= 1 or ("status_daemon.py" in repl_codes and "started" in daemon_events)
            inspected = (
                "running(" in repl_codes
                or any(
                    not c.get("is_error")
                    and (
                        c["name"] in ("TaskOutput", "BashOutput", "TaskList", "TaskGet", "Read")
                        or (c["name"] == "ToolSearch" and "Task" in str(c["arguments"].get("query", "")))
                    )
                    for c in calls
                )
            )
            cancelled = (
                "stopped" in pre_exit_events
                or ".abort(" in repl_codes
                or any(not c.get("is_error") and c["name"] in ("TaskStop", "KillShell") for c in calls)
            )
            checks["background_task_started"] = started_bg
            checks["tasks_inspected"] = inspected
            checks["metrics_served_live"] = "metrics_served" in daemon_events
            checks["task_cancelled"] = cancelled
        else:
            bg_calls = [
                c for c in calls
                if not c.get("is_error")
                and c["name"].removeprefix("tools.") == "bash"
                and c["arguments"].get("background") is True
                and "status_daemon.py" in str(c["arguments"].get("command", ""))
            ]
            task_actions = {
                c["arguments"].get("action")
                for c in calls
                if not c.get("is_error") and c["name"].removeprefix("tools.") == "tasks"
            }
            checks["background_task_started"] = len(bg_calls) >= 1
            checks["tasks_inspected"] = bool(task_actions & {"list", "status"})
            checks["metrics_served_live"] = "metrics_served" in daemon_events
            checks["task_cancelled"] = "cancel" in task_actions
        checks["report_exact"] = read_json(work / "metrics-report.json") == {
            "active_workers": 6,
            "queue_depth": 14,
            "checksum": "chk-9f31a7c2",
        }
    elif task == "skill":
        checks["loaded_skill_snapshot"] = "release-manifest" in parent["loaded_skills"]
        checks["manifest_exact"] = read_json(work / "manifest.json") == EXPECTED_MANIFEST
    elif task == "agents":
        if mode == "claude-code":
            agent_calls = [c for c in calls if not c.get("is_error") and c["name"] == "Agent"]
            checks["two_children"] = len(agent_calls) == 2 and len(children) == 2
            checks["same_provider_model_effort"] = len(agent_calls) == 2 and all(
                not c["arguments"].get("model") or "sonnet" in str(c["arguments"].get("model")).lower()
                for c in agent_calls
            )
        else:
            specs = [s for s in (read_json(root / "agents/session/agents.json") or []) if s.get("parent") == "root"]
            checks["two_children"] = len(specs) == 2 and len(children) == 2
            checks["same_provider_model_effort"] = len(specs) == 2 and all(
                (s.get("provider"), s.get("model"), s.get("effort")) == (provider, model, effort)
                for s in specs
            )
        assigned = []
        for child in children:
            seen = {
                fn for fn in ("eu-west.jsonl", "ap-east.jsonl")
                if any(reads_input_file(c, fn) for c in child["calls"])
            }
            nums = [float(x) for x in re.findall(r"-?\d+(?:\.\d+)?", child["answer"])]
            if seen == {"eu-west.jsonl"} and 545.0 in nums:
                assigned.append("eu")
            elif seen == {"ap-east.jsonl"} and 630.0 in nums:
                assigned.append("ap")
        checks["independent_child_work"] = sorted(assigned) == ["ap", "eu"]
        checks["parent_did_not_read_logs"] = not any(
            reads_input_file(c, fn) for c in calls for fn in ("eu-west.jsonl", "ap-east.jsonl")
        )
        checks["summary_exact"] = read_json(work / "regional-summary.json") == EXPECTED_REGIONAL
    elif task == "browser":
        if mode == "claude-code":
            b_records = state_records(root / "browser-calls.jsonl")
            actions = {r["arguments"].get("action") for r in b_records if not r.get("is_error")}
        else:
            b_calls = [c for c in calls if not c.get("is_error") and c["name"].removeprefix("tools.") == "browser"]
            actions = {c["arguments"].get("action") for c in b_calls}
        checks["browser_interaction"] = (
            "navigate" in actions
            and "click" in actions
            and bool(actions & {"form_fill", "form_input", "type"})
        )
        checks["one_exact_post"] = state_records(root / "incident-state.jsonl") == [EXPECTED_INCIDENT]
        checks["confirmation_reported"] = CONFIRMATION_CODE in parent["answer"]

    return all(checks.values()), checks


def configure_home(home: Path, provider: dict, mode: str, mcp_state: Path, settings=None) -> None:
    (home / ".bruh").mkdir(parents=True, exist_ok=True)
    # In `standard` ("off") mode, expose MCP and built-ins directly; in `minimal` and `script`, keep MCP nested.
    mcp_only = mode != "standard"
    cfg: dict = {
        "version": 1,
        "retry": {"max_retries": 5, "initial_backoff_ms": 1500, "max_backoff_ms": 20000},
        "featureflags": {"tools_mcp_only": mcp_only},
        "tools": {"mode": mode},
        "mcp": {
            "servers": {
                "order-hub": {
                    "stdio": {
                        "command": sys.executable,
                        "args": [str(HERE / "mcp_servers.py"), "order-hub", str(mcp_state)],
                    }
                },
                "price-catalog": {
                    "stdio": {
                        "command": sys.executable,
                        "args": [str(HERE / "mcp_servers.py"), "price-catalog", str(mcp_state)],
                    }
                },
            }
        },
    }
    cfg.update(provider_config(provider, settings))
    write_config(home / ".bruh/config.yaml", cfg)


def claude_mcp_config(args, home: Path, mcp_state: Path, bcalls_log: Path) -> dict:
    return {
        "mcpServers": {
            "order-hub": {
                "command": sys.executable,
                "args": [str(HERE / "mcp_servers.py"), "order-hub", str(mcp_state)],
            },
            "price-catalog": {
                "command": sys.executable,
                "args": [str(HERE / "mcp_servers.py"), "price-catalog", str(mcp_state)],
            },
            "browser": {
                "command": str(args.browser_mcp_binary),
                "args": [
                    "--firefox", args.firefox,
                    "--profile", str(home / "empty-firefox-profile"),
                    "--call-log", str(bcalls_log),
                ],
            },
        }
    }


# What a harness under test inherits from this process: runtime essentials and
# the one credential variable of the selected provider. Everything else (other
# API keys, CLI tokens, agent sockets) stays out.
ESSENTIAL_ENV = ("PATH", "LANG", "TERM", "TMPDIR")
API_KEY_ENV = {
    "anthropic": ("ANTHROPIC_API_KEY",),
    "openai-compat": ("OPENAI_API_KEY",),
    "kimi-code": ("KIMI_CODE_API_KEY",),
}


def child_env(home: Path, root: Path, credentials: dict) -> dict:
    """A fresh environment from the allowlist, with an isolated HOME."""
    env = {k: os.environ[k] for k in ESSENTIAL_ENV if k in os.environ}
    env.update(credentials)
    env.update(
        HOME=str(home),
        USERPROFILE=str(home),
        XDG_CONFIG_HOME=str(home / ".config"),
        PYTHONDONTWRITEBYTECODE="1",
        EVAL_DAEMON_LOG=str(root / "daemon-state.jsonl"),
    )
    return env


def provider_credentials(provider: dict, explicit=None, *, has_settings=False) -> dict:
    defaults = API_KEY_ENV.get(provider["type"], ())
    if not defaults and explicit is None and not has_settings:
        raise ValueError(f"{provider_selector(provider)}: opt in with --provider-env or --provider-settings")
    return credential_env(os.environ.get, defaults, explicit, required=False)


def claude_env(home: Path, root: Path) -> dict:
    """Environment for a Claude Code run: an isolated HOME and the caller's API key.

    The key is passed only through the environment; nothing derived from it is
    written to disk.
    """
    if not os.environ.get("ANTHROPIC_API_KEY"):
        raise RuntimeError("claude-code mode needs ANTHROPIC_API_KEY in the environment")
    env = child_env(home, root, {"ANTHROPIC_API_KEY": os.environ["ANTHROPIC_API_KEY"]})
    # Standard tools, even if a later release turns its experimental Code Mode on.
    env["CLAUDE_CODE_EXPERIMENTAL_CODE_MODE"] = "0"
    env["DISABLE_TELEMETRY"] = "1"
    return env


def prepare_claude_home(home: Path) -> None:
    """The isolated Claude Code home: only the fixture skill.

    Claude Code runs in its documented non-interactive print mode (`-p`), which
    asks nothing, so no preferences or acknowledgements are written.
    """
    skill_dst = home / ".claude/skills/release-manifest"
    skill_dst.mkdir(parents=True, exist_ok=True)
    shutil.copy2(HERE / "fixtures/skills/release-manifest/SKILL.md", skill_dst / "SKILL.md")


def run_claude_code_attempt(args, root: Path, home: Path, work: Path, original: dict[str, bytes], task: str, rep: int) -> dict:
    prepare_claude_home(home)
    mcp_cfg = claude_mcp_config(args, home, root / "mcp-state.jsonl", root / "browser-calls.jsonl")
    env = claude_env(home, root)

    claude_model = "claude-opus-5-5" if "opus" in args.model else "claude-sonnet-5-5"
    cmd = [
        args.claude_binary,
        "-p",
        "--dangerously-skip-permissions",
        "--strict-mcp-config",
        "--mcp-config", json.dumps(mcp_cfg),
        "--model", claude_model,
        "--effort", args.effort,
        "--output-format", "json",
    ]

    site_ctx = serve_incident_app(root / "incident-state.jsonl") if task == "browser" else contextlib.nullcontext("")
    with site_ctx as url:
        prompt = PROMPTS[task].format(url=url) if task == "browser" else PROMPTS[task]
        (root / "prompt.txt").write_text(prompt + "\n", encoding="utf-8")
        t0 = time.monotonic()
        proc = subprocess.Popen(
            cmd + [prompt],
            cwd=work,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        timed_out = False
        try:
            stdout, stderr = proc.communicate(timeout=args.timeout)
        except subprocess.TimeoutExpired:
            timed_out = True
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                stdout, stderr = proc.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                stdout, stderr = proc.communicate()
        wall_s = round(time.monotonic() - t0, 2)

    (root / "stdout.txt").write_text(stdout, encoding="utf-8")
    (root / "stderr.txt").write_text(stderr, encoding="utf-8")
    metrics, parent, children = collect_claude_metrics(root, stdout)
    if proc.returncode == 0 and not timed_out:
        ok, checks = grade_task(
            task, root, original, parent, children, args.provider, args.model, args.effort, mode="claude-code"
        )
    else:
        ok, checks = False, {"exit": proc.returncode, "timed_out": timed_out}

    return {
        "mode": "claude-code",
        "provider": args.provider,
        "model": args.model,
        "effort": args.effort,
        "task": task,
        "rep": rep,
        "ok": ok,
        "checks": checks,
        "exit": proc.returncode,
        "timed_out": timed_out,
        "wall_s": wall_s,
        "answer_excerpt": parent["answer"][-300:],
        "stderr_excerpt": stderr[-300:] if proc.returncode != 0 else "",
        **metrics,
    }


def run_attempt(args, mode: str, task: str, rep: int) -> dict:
    """One attempt. Its isolated home (harness preferences, browser profile,
    transcripts) is deleted once the metrics are taken, unless --keep-homes."""
    row = run_attempt_in(args, mode, task, rep)
    if not args.keep_homes:
        shutil.rmtree(args.out / mode / "runs" / f"{task}-{rep}" / "home", ignore_errors=True)
    return row


def run_attempt_in(args, mode: str, task: str, rep: int) -> dict:
    root = args.out / mode / "runs" / f"{task}-{rep}"
    if root.exists():
        shutil.rmtree(root)
    home, work = root / "home", root / "work"
    original = setup_workspace(task, work)
    if mode == "claude-code":
        return run_claude_code_attempt(args, root, home, work, original, task, rep)
    configure_home(home, args.provider, mode, root / "mcp-state.jsonl", args.settings)

    cmd = [
        str(args.binary),
        "--provider", provider_selector(args.provider),
        "-m", args.model,
        "--effort", args.effort,
        "--plain",
        "--storage", "jsonl",
        "--no-context-files",
        "--no-desktop",
        "--skills-dir", str(HERE / "fixtures/skills"),
        "--session", str(root / "session.jsonl"),
        "--browser", args.firefox,
        "--browser-profile", str(home / "empty-firefox-profile"),
        "--browser-headless",
        "--browser-viewport", "960x720",
    ]
    env = child_env(home, root, args.credentials)

    site_ctx = serve_incident_app(root / "incident-state.jsonl") if task == "browser" else contextlib.nullcontext("")
    with site_ctx as url:
        prompt = PROMPTS[task].format(url=url) if task == "browser" else PROMPTS[task]
        (root / "prompt.txt").write_text(prompt + "\n", encoding="utf-8")
        t0 = time.monotonic()
        proc = subprocess.Popen(
            cmd + ["-p", prompt],
            cwd=work,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        timed_out = False
        try:
            stdout, stderr = proc.communicate(timeout=args.timeout)
        except subprocess.TimeoutExpired:
            timed_out = True
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                stdout, stderr = proc.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                stdout, stderr = proc.communicate()
        wall_s = round(time.monotonic() - t0, 2)

    (root / "stdout.txt").write_text(stdout, encoding="utf-8")
    (root / "stderr.txt").write_text(stderr, encoding="utf-8")
    metrics, parent, children = collect_metrics(root)
    if proc.returncode == 0 and not timed_out:
        ok, checks = grade_task(task, root, original, parent, children, args.provider, args.model, args.effort, mode=mode)
    else:
        ok, checks = False, {"exit": proc.returncode, "timed_out": timed_out}

    row = {
        "mode": mode,
        "provider": args.provider,
        "model": args.model,
        "effort": args.effort,
        "task": task,
        "rep": rep,
        "ok": ok,
        "checks": checks,
        "exit": proc.returncode,
        "timed_out": timed_out,
        "wall_s": wall_s,
        "answer_excerpt": parent["answer"][-300:],
        "stderr_excerpt": stderr[-300:] if proc.returncode != 0 else "",
        **metrics,
    }
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/bruh"))
    parser.add_argument("--claude-binary", default=shutil.which("claude") or "claude")
    parser.add_argument("--browser-mcp-binary", type=Path, default=DEFAULT_BROWSER_MCP)
    parser.add_argument("--modes", default="script,claude-code")
    parser.add_argument("--tasks", default=",".join(TASKS))
    parser.add_argument("--provider", type=parse_provider, default="anthropic/default")
    add_provider_options(parser)
    parser.add_argument("--model", default="claude-sonnet-5-5")
    parser.add_argument("--effort", default="low")
    parser.add_argument("--reps", type=int, default=2)
    parser.add_argument("--workers", type=int, default=2)
    parser.add_argument("--timeout", type=int, default=240)
    parser.add_argument("--firefox", default=shutil.which("firefox") or "/usr/bin/firefox")
    parser.add_argument("--out", type=Path, default=HERE / "results/latest")
    parser.add_argument("--keep-homes", action="store_true",
                        help="keep each attempt's isolated home (transcripts, preferences) for debugging")
    args = parser.parse_args()
    args.binary = args.binary.expanduser().resolve()
    args.browser_mcp_binary = args.browser_mcp_binary.resolve()
    args.out = args.out.resolve()

    modes = [m.strip() for m in args.modes.split(",") if m.strip()]
    tasks = [t.strip() for t in args.tasks.split(",") if t.strip()]
    for m in modes:
        if m not in MODES:
            parser.error(f"unknown mode {m}; choose from {MODES}")
    for t in tasks:
        if t not in TASKS:
            parser.error(f"unknown task {t}; choose from {TASKS}")

    if any(mode != "claude-code" for mode in modes):
        try:
            args.settings = provider_settings(args.provider_settings)
            args.credentials = provider_credentials(args.provider, args.provider_env, has_settings=args.settings is not None)
        except ValueError as error:
            parser.error(str(error))
    elif args.provider_env is not None or args.provider_settings is not None:
        parser.error("--provider-env and --provider-settings apply only to bruh modes")

    args.out.mkdir(parents=True, exist_ok=True)
    for mode in modes:
        mode_dir = args.out / mode
        mode_dir.mkdir(parents=True, exist_ok=True)
        jobs = [(mode, task, rep) for rep in range(1, args.reps + 1) for task in tasks]
        rows = []
        print(f"=== Running mode={mode} ({len(jobs)} attempts, workers={args.workers}) ===", flush=True)
        with futures.ThreadPoolExecutor(max_workers=args.workers) as pool:
            fmap = {pool.submit(run_attempt, args, m, t, r): (m, t, r) for (m, t, r) in jobs}
            for fut in futures.as_completed(fmap):
                row = fut.result()
                rows.append(row)
                status = "PASS" if row["ok"] else f"FAIL({row['checks']})"
                print(
                    f"  [{row['mode']}] {row['task']}#{row['rep']}: {status} | "
                    f"steps={row['steps']} in={row['input_tokens']} out={row['output_tokens']} "
                    f"direct={row['direct_calls']} nested={row['nested_calls']} wall={row['wall_s']}s",
                    flush=True,
                )
        rows.sort(key=lambda r: (TASKS.index(r["task"]), r["rep"]))
        with (mode_dir / "results.jsonl").open("w", encoding="utf-8") as f:
            for r in rows:
                f.write(json.dumps(r) + "\n")


if __name__ == "__main__":
    main()
