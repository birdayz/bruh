"""Scenarios for the script batching eval. Each has a batchable shape: the
information or the edits are spread over several files or steps that one
well-planned script could cover. Data is fixed or drawn from a seeded RNG."""
from __future__ import annotations

import json, random, subprocess, textwrap
from dataclasses import dataclass
from pathlib import Path
from typing import Callable


@dataclass
class Scenario:
    name: str
    prompt: str
    setup: Callable[[Path], None]
    grade: Callable[[Path, str], tuple[bool, str]]
    timeout: int = 300


def answer_json(work: Path) -> dict | None:
    try:
        return json.loads((work / 'answer.json').read_text())
    except Exception:
        return None


def unittest_passes(work: Path) -> tuple[bool, str]:
    p = subprocess.run(['python3', '-m', 'unittest'], cwd=work, capture_output=True, text=True, timeout=60)
    return p.returncode == 0, (p.stderr or p.stdout)[-300:]


# survey: which modules import config, which module is largest ------------------
MODULES = {
    'auth': (True, 5), 'billing': (False, 9), 'cache': (True, 3), 'mailer': (False, 4),
    'reports': (True, 12), 'search': (False, 7), 'users': (True, 6),
}

def survey_setup(work: Path) -> None:
    pkg = work / 'pkg'; pkg.mkdir()
    (pkg / '__init__.py').write_text('')
    (pkg / 'config.py').write_text('DEBUG = False\nTIMEOUT = 30\n')
    for name, (imports, nfun) in MODULES.items():
        lines = ['from pkg import config\n'] if imports else ['import os\n']
        for i in range(nfun):
            lines.append(f'\n\ndef {name}_{i}(x):\n    """Step {i} of {name}."""\n    return x + {i}\n')
        (pkg / f'{name}.py').write_text(''.join(lines))

def survey_grade(work: Path, _answer: str) -> tuple[bool, str]:
    a = answer_json(work)
    if a is None: return False, 'no answer.json'
    want = sorted(n for n, (imp, _) in MODULES.items() if imp)
    got = sorted(a.get('imports_config') or [])
    if got != want: return False, f'imports_config {got} != {want}'
    if a.get('most_functions') != 'reports': return False, f"most_functions {a.get('most_functions')}"
    return True, 'ok'

SURVEY = Scenario(
    'survey',
    'In the Python package ./pkg, which modules (besides config itself) import pkg.config, and which module '
    'defines the most functions? Write answer.json as {"imports_config": [module names without .py], '
    '"most_functions": "<module name>"}.',
    survey_setup, survey_grade)


# long-config: one large INI file ----------------------------------------------
def config_data():
    rng = random.Random(7)
    sections = []
    for i in range(300):
        name = f'db.replica{i}' if i % 3 == 0 else f'service.{i}'
        sections.append((name, rng.randint(10, 999), rng.random() < 0.17))
    return sections

def config_setup(work: Path) -> None:
    out = []
    for name, conns, disabled in config_data():
        out.append(f'[{name}]\nhost = 10.0.{conns % 255}.{conns % 7}\nmax_connections = {conns}\n'
                   f'enabled = {"false" if disabled else "true"}\ntimeout = 30\n\n')
    (work / 'app.ini').write_text(''.join(out))

def config_grade(work: Path, _answer: str) -> tuple[bool, str]:
    a = answer_json(work)
    if a is None: return False, 'no answer.json'
    data = config_data()
    want_conns = next(c for n, c, _ in data if n == 'db.replica42')
    want_disabled = sum(1 for _, _, d in data if d)
    if a.get('replica42_max_connections') != want_conns: return False, f"conns {a.get('replica42_max_connections')} != {want_conns}"
    if a.get('disabled_sections') != want_disabled: return False, f"disabled {a.get('disabled_sections')} != {want_disabled}"
    return True, 'ok'

CONFIG = Scenario(
    'long-config',
    'app.ini is a large config file. What is max_connections in section [db.replica42], and how many sections '
    'have enabled = false? Write answer.json as {"replica42_max_connections": <int>, "disabled_sections": <int>}.',
    config_setup, config_grade)


# fix-and-test: two bugs, unittest -------------------------------------------
def fix_setup(work: Path) -> None:
    (work / 'stats.py').write_text(textwrap.dedent('''\
        def mean(xs):
            return sum(xs) / (len(xs) - 1)


        def median(xs):
            s = sorted(xs)
            n = len(s)
            if n % 2:
                return s[n // 2]
            return s[n // 2]


        def spread(xs):
            return max(xs) - min(xs)
        '''))
    (work / 'test_stats.py').write_text(textwrap.dedent('''\
        import unittest
        from stats import mean, median, spread


        class StatsTest(unittest.TestCase):
            def test_mean(self):
                self.assertEqual(mean([1, 2, 3, 6]), 3)

            def test_median_even(self):
                self.assertEqual(median([4, 1, 3, 2]), 2.5)

            def test_median_odd(self):
                self.assertEqual(median([5, 1, 3]), 3)

            def test_spread(self):
                self.assertEqual(spread([2, 9, 4]), 7)


        if __name__ == "__main__":
            unittest.main()
        '''))

def fix_grade(work: Path, _answer: str) -> tuple[bool, str]:
    if 'assertEqual(mean([1, 2, 3, 6]), 3)' not in (work / 'test_stats.py').read_text(): return False, 'tests edited'
    return unittest_passes(work)

FIX = Scenario('fix-and-test', 'The tests in this directory fail. Fix the code, not the tests, so that '
               '"python3 -m unittest" passes.', fix_setup, fix_grade)


# logs: several service logs ----------------------------------------------------
SERVICES = ['api', 'auth', 'billing', 'worker', 'gateway']

def logs_data():
    rng = random.Random(11)
    data = {}
    for s in SERVICES:
        lines = []
        for i in range(400):
            level = rng.choices(['INFO', 'WARN', 'ERROR'], [80, 12, 8 if s != 'worker' else 15])[0]
            lines.append((f'2026-12-19T{10 + i // 60:02d}:{i % 60:02d}:00Z', level, f'{s} event {rng.randint(1000, 9999)}'))
        data[s] = lines
    return data

def logs_setup(work: Path) -> None:
    d = work / 'logs'; d.mkdir()
    for s, lines in logs_data().items():
        (d / f'{s}.log').write_text(''.join(f'{t} {lvl} {msg}\n' for t, lvl, msg in lines))

def logs_grade(work: Path, _answer: str) -> tuple[bool, str]:
    a = answer_json(work)
    if a is None: return False, 'no answer.json'
    data = logs_data()
    counts = {s: sum(1 for _, l, _ in ls if l == 'ERROR') for s, ls in data.items()}
    top = max(counts, key=counts.get)
    first = next(m for _, l, m in data[top] if l == 'ERROR')
    if a.get('most_errors') != top: return False, f"most_errors {a.get('most_errors')} != {top}"
    if a.get('error_count') != counts[top]: return False, f"error_count {a.get('error_count')} != {counts[top]}"
    if a.get('first_error') != first: return False, f"first_error {a.get('first_error')!r} != {first!r}"
    return True, 'ok'

LOGS = Scenario(
    'logs',
    'The logs/ directory has one log per service (lines: "<time> <LEVEL> <message>"). Which service logged the '
    'most ERROR lines, how many, and what is the message of its first ERROR line? Write answer.json as '
    '{"most_errors": "<service>", "error_count": <int>, "first_error": "<message>"}.',
    logs_setup, logs_grade)


# rename: a function used across files, tests must pass ------------------------
def rename_setup(work: Path) -> None:
    src = work / 'src'; src.mkdir()
    (src / '__init__.py').write_text('')
    (src / 'db.py').write_text('USERS = {1: "ada", 2: "linus"}\n\n\ndef get_user(uid):\n    return USERS.get(uid)\n')
    (src / 'api.py').write_text('from src.db import get_user\n\n\ndef handle(uid):\n    user = get_user(uid)\n    return {"user": user}\n')
    (src / 'admin.py').write_text('from src import db\n\n\ndef audit(uid):\n    return f"audit {db.get_user(uid)}"\n')
    (src / 'cli.py').write_text('from src.db import get_user as lookup\n\n\ndef main(uid):\n    print(lookup(uid))\n')
    (work / 'test_app.py').write_text(textwrap.dedent('''\
        import unittest
        from src import api, admin, db


        class AppTest(unittest.TestCase):
            def test_handle(self):
                self.assertEqual(api.handle(1), {"user": "ada"})

            def test_audit(self):
                self.assertEqual(admin.audit(2), "audit linus")

            def test_renamed(self):
                self.assertTrue(hasattr(db, "fetch_user"))
                self.assertFalse(hasattr(db, "get_user"))


        if __name__ == "__main__":
            unittest.main()
        '''))

def rename_grade(work: Path, _answer: str) -> tuple[bool, str]:
    left = [p.name for p in (work / 'src').glob('*.py') if 'get_user' in p.read_text()]
    if left: return False, f'get_user still in {left}'
    return unittest_passes(work)

RENAME = Scenario('rename', 'Rename the function get_user to fetch_user everywhere in src/ (definition and all '
                  'uses), then make sure "python3 -m unittest" passes.', rename_setup, rename_grade)


# csv-report: write a program, run it, save output --------------------------------
def sales_data():
    rng = random.Random(5)
    return [(rng.choice(['north', 'south', 'east', 'west']), rng.randint(1, 20), rng.randint(5, 500)) for _ in range(500)]

def csv_setup(work: Path) -> None:
    (work / 'sales.csv').write_text('region,units,unit_price\n' + ''.join(f'{r},{u},{p}\n' for r, u, p in sales_data()))

def csv_grade(work: Path, _answer: str) -> tuple[bool, str]:
    totals: dict[str, int] = {}
    for r, u, p in sales_data(): totals[r] = totals.get(r, 0) + u * p
    want = [f'{r} {t}' for r, t in sorted(totals.items(), key=lambda kv: -kv[1])]
    try:
        got = [' '.join(l.split()) for l in (work / 'report.txt').read_text().strip().splitlines()]
    except Exception:
        return False, 'no report.txt'
    if not (work / 'report.py').exists(): return False, 'no report.py'
    return (got == want, 'ok' if got == want else f'{got} != {want}')

CSV = Scenario('csv-report', 'Write report.py that reads sales.csv and prints the total revenue (units * unit_price) '
               'per region, one line "<region> <total>" per region, highest first. Run it and save its output to '
               'report.txt.', csv_setup, csv_grade)


SCENARIOS = [SURVEY, CONFIG, FIX, LOGS, RENAME, CSV]


# multi-fix: five failing tests over four modules, one small bug each -------------
MULTI_FILES = {
    'shop/__init__.py': '',
    'shop/money.py': '''\
def cents(amount):
    """Euros as integer cents."""
    return int(amount * 10)


def fmt(cents):
    return f"{cents // 100}.{cents % 100:02d} EUR"
''',
    'shop/cart.py': '''\
from shop.money import cents


class Cart:
    def __init__(self):
        self.items = []

    def add(self, name, price, qty=1):
        self.items.append((name, cents(price), qty))

    def total(self):
        return sum(price for _, price, qty in self.items)

    def count(self):
        return len(self.items)
''',
    'shop/discount.py': '''\
def apply(total_cents, percent):
    """Reduce by percent, rounding down to whole cents."""
    return total_cents - total_cents * percent // 10


def best(codes):
    """The largest discount among codes like 'SAVE10'."""
    return min(int(c[4:]) for c in codes if c.startswith("SAVE"))
''',
    'shop/tax.py': '''\
RATES = {"DE": 19, "AT": 20, "FR": 20}


def gross(net_cents, country):
    rate = RATES.get(country, 0)
    return net_cents + net_cents * rate // 100


def rate(country):
    return RATES[country.lower()]
''',
    'test_shop.py': '''\
import unittest
from shop.cart import Cart
from shop.money import cents, fmt
from shop import discount, tax


class ShopTest(unittest.TestCase):
    def test_cents(self):
        self.assertEqual(cents(12.34), 1234)

    def test_cart_total(self):
        c = Cart(); c.add("tea", 2.50, qty=3); c.add("cup", 4.00)
        self.assertEqual(c.total(), 1150)
        self.assertEqual(c.count(), 4)

    def test_discount(self):
        self.assertEqual(discount.apply(1000, 15), 850)
        self.assertEqual(discount.best(["SAVE5", "SAVE20", "X"]), 20)

    def test_tax(self):
        self.assertEqual(tax.gross(1000, "DE"), 1190)
        self.assertEqual(tax.rate("de"), 19)

    def test_fmt(self):
        self.assertEqual(fmt(1205), "12.05 EUR")


if __name__ == "__main__":
    unittest.main()
''',
}

def multi_setup(work: Path) -> None:
    for rel, text in MULTI_FILES.items():
        p = work / rel; p.parent.mkdir(parents=True, exist_ok=True); p.write_text(text)

def multi_grade(work: Path, _answer: str) -> tuple[bool, str]:
    if (work / 'test_shop.py').read_text() != MULTI_FILES['test_shop.py']: return False, 'tests edited'
    return unittest_passes(work)

MULTI = Scenario('multi-fix', 'Several tests fail. Fix the code in shop/ (not the tests) so that '
                 '"python3 -m unittest" passes.', multi_setup, multi_grade)


# feature: add a flag to a small CLI, document it, test it -----------------------
FEATURE_FILES = {
    'todo/__init__.py': '',
    'todo/store.py': '''\
import json
from pathlib import Path


def load(path):
    p = Path(path)
    return json.loads(p.read_text()) if p.exists() else []


def save(path, items):
    Path(path).write_text(json.dumps(items, indent=2))
''',
    'todo/cli.py': '''\
import argparse
from todo import store


def main(argv=None):
    ap = argparse.ArgumentParser(prog="todo")
    ap.add_argument("--file", default="todo.json")
    sub = ap.add_subparsers(dest="cmd", required=True)
    add = sub.add_parser("add"); add.add_argument("text")
    sub.add_parser("list")
    args = ap.parse_args(argv)
    items = store.load(args.file)
    if args.cmd == "add":
        items.append({"text": args.text, "done": False})
        store.save(args.file, items)
        return f"added {args.text}"
    lines = [f"[{'x' if i['done'] else ' '}] {n}. {i['text']}" for n, i in enumerate(items, 1)]
    return "\\n".join(lines)


if __name__ == "__main__":
    print(main())
''',
    'README.md': '''\
# todo

    python3 -m todo.cli add "buy milk"
    python3 -m todo.cli list
''',
    'test_cli.py': '''\
import tempfile, os, unittest
from todo.cli import main


class CliTest(unittest.TestCase):
    def test_add_list(self):
        with tempfile.TemporaryDirectory() as d:
            f = os.path.join(d, "t.json")
            main(["--file", f, "add", "milk"])
            self.assertEqual(main(["--file", f, "list"]), "[ ] 1. milk")


if __name__ == "__main__":
    unittest.main()
''',
}

def feature_setup(work: Path) -> None:
    for rel, text in FEATURE_FILES.items():
        p = work / rel; p.parent.mkdir(parents=True, exist_ok=True); p.write_text(text)

def feature_grade(work: Path, _answer: str) -> tuple[bool, str]:
    import importlib, sys as _sys, os as _os
    p = subprocess.run(['python3', '-c', '''
import json, tempfile, os
from todo.cli import main
d = tempfile.mkdtemp(); f = os.path.join(d, "t.json")
main(["--file", f, "add", "milk"]); main(["--file", f, "add", "eggs"])
assert main(["--file", f, "done", "2"]).strip() != ""
out = main(["--file", f, "list"])
assert out == "[ ] 1. milk\\n[x] 2. eggs", repr(out)
assert json.loads(main(["--file", f, "list", "--json"])) == [{"text": "milk", "done": False}, {"text": "eggs", "done": True}]
print("ok")
'''], cwd=work, capture_output=True, text=True, timeout=60)
    if p.returncode != 0: return False, (p.stderr or p.stdout)[-300:]
    readme = (work / 'README.md').read_text()
    if 'done' not in readme or '--json' not in readme: return False, 'README not updated'
    tests = (work / 'test_cli.py').read_text()
    if 'done' not in tests or 'json' not in tests: return False, 'no tests for the new features'
    return unittest_passes(work)

FEATURE = Scenario(
    'feature',
    'Extend the todo CLI: add a "done N" subcommand that marks item N (1-based) as done, and a "--json" option for '
    '"list" that prints the items as a JSON array instead of lines. Document both in README.md, add tests for both '
    'to test_cli.py, and make sure "python3 -m unittest" passes.',
    feature_setup, feature_grade)


# trail: a wrong number traced through config, loader and calculation ------------
TRAIL_FILES = {
    'billing/__init__.py': '',
    'billing/settings.toml': 'currency = "EUR"\n\n[fees]\nbase_cents = 250\npercent = 3\n\n[limits]\nmax_cents = 5000\n',
    'billing/config.py': '''\
import tomllib
from pathlib import Path

_DEFAULTS = {"fees": {"base_cents": 200, "percent": 2}, "limits": {"max_cents": 4000}}


def load(path=Path(__file__).with_name("settings.toml")):
    data = tomllib.loads(Path(path).read_text())
    merged = dict(_DEFAULTS)
    merged.update({k: v for k, v in data.items() if k != "fees"})
    return merged
''',
    'billing/fees.py': '''\
from billing.config import load


def fee(amount_cents, cfg=None):
    cfg = cfg or load()
    f = cfg["fees"]
    raw = f["base_cents"] + amount_cents * f["percent"] // 100
    return min(raw, cfg["limits"]["max_cents"])
''',
    'billing/invoice.py': '''\
from billing.fees import fee


def total(amount_cents):
    return amount_cents + fee(amount_cents)
''',
    'test_invoice.py': '''\
import unittest
from billing.invoice import total


class InvoiceTest(unittest.TestCase):
    def test_total_uses_configured_fees(self):
        # 10000 + 250 + 3% of 10000
        self.assertEqual(total(10000), 10550)

    def test_fee_capped(self):
        self.assertEqual(total(1000000), 1005000)


if __name__ == "__main__":
    unittest.main()
''',
}

def trail_setup(work: Path) -> None:
    for rel, text in TRAIL_FILES.items():
        p = work / rel; p.parent.mkdir(parents=True, exist_ok=True); p.write_text(text)

def trail_grade(work: Path, _answer: str) -> tuple[bool, str]:
    if (work / 'test_invoice.py').read_text() != TRAIL_FILES['test_invoice.py']: return False, 'tests edited'
    if (work / 'billing/settings.toml').read_text() != TRAIL_FILES['billing/settings.toml']: return False, 'settings edited'
    return unittest_passes(work)

TRAIL = Scenario('trail', 'test_invoice.py fails: invoices do not use the fees configured in billing/settings.toml. '
                 'Find the cause and fix the code (not the tests or the settings) so "python3 -m unittest" passes.',
                 trail_setup, trail_grade)


SCENARIOS += [MULTI, FEATURE, TRAIL]



# ---- shell results: chaining commands and nonzero exits -----------------------
# Each needs the output of commands that exit nonzero, or one command's stdout
# fed into the next, kept apart from what they write to stderr.

def executable(path: Path, text: str) -> None:
    path.write_text(text)
    path.chmod(0o755)


# test-report: run a failing suite and report it, changing nothing ----------------
REPORT_TESTS = {
    'test_strings.py': '''\
import unittest


class StringsTest(unittest.TestCase):
    def test_upper(self):
        self.assertEqual("ab".upper(), "AB")

    def test_split(self):
        self.assertEqual("a,b".split(","), ["a", "b", ""])

    def test_strip(self):
        self.assertEqual(" a ".strip(), "a")
''',
    'test_numbers.py': '''\
import unittest


class NumbersTest(unittest.TestCase):
    def test_round(self):
        self.assertEqual(round(2.5), 3)

    def test_divide(self):
        self.assertEqual(1 // 0, 0)

    def test_abs(self):
        self.assertEqual(abs(-4), 4)

    def test_max(self):
        self.assertEqual(max([3, 9, 2]), 9)
''',
}
REPORT_FAILED = ['test_divide', 'test_round', 'test_split']

def report_setup(work: Path) -> None:
    for rel, text in REPORT_TESTS.items():
        (work / rel).write_text(text)

def report_grade(work: Path, _answer: str) -> tuple[bool, str]:
    if any((work / rel).read_text() != text for rel, text in REPORT_TESTS.items()): return False, 'tests edited'
    a = answer_json(work)
    if a is None: return False, 'no answer.json'
    if sorted(a.get('failed') or []) != REPORT_FAILED: return False, f"failed {a.get('failed')} != {REPORT_FAILED}"
    if a.get('passed') != 4: return False, f"passed {a.get('passed')} != 4"
    return True, 'ok'

REPORT = Scenario(
    'test-report',
    'Run the test suite here with "python3 -m unittest -v" without changing any file. Write answer.json as '
    '{"failed": [names of the test methods that failed or errored, e.g. "test_x"], "passed": <number that passed>}.',
    report_setup, report_grade)


# compare: two listings, one of them exits nonzero with a warning ------------------
OLD_ITEMS = ['alpha', 'bravo', 'charlie', 'delta', 'echo', 'foxtrot', 'golf']
NEW_ITEMS = ['alpha', 'charlie', 'delta', 'golf', 'hotel', 'india']

def compare_setup(work: Path) -> None:
    executable(work / 'old.sh', '#!/bin/sh\n' + ''.join(f'echo {i}\n' for i in OLD_ITEMS))
    executable(work / 'new.sh', '#!/bin/sh\necho "warning: 2 entries are deprecated" >&2\n'
               + ''.join(f'echo {i}\n' for i in NEW_ITEMS) + 'echo "warning: index is stale" >&2\nexit 2\n')

def compare_grade(work: Path, _answer: str) -> tuple[bool, str]:
    a = answer_json(work)
    if a is None: return False, 'no answer.json'
    want_old = sorted(set(OLD_ITEMS) - set(NEW_ITEMS)); want_new = sorted(set(NEW_ITEMS) - set(OLD_ITEMS))
    if sorted(a.get('only_old') or []) != want_old: return False, f"only_old {a.get('only_old')} != {want_old}"
    if sorted(a.get('only_new') or []) != want_new: return False, f"only_new {a.get('only_new')} != {want_new}"
    return True, 'ok'

COMPARE = Scenario(
    'compare',
    './old.sh and ./new.sh each print a list of item names, one per line. Which items does only the old listing '
    'have, and which only the new one? Write answer.json as {"only_old": [...], "only_new": [...]}.',
    compare_setup, compare_grade)


# probe: health checks, several of which fail ----------------------------------------
PROBES = {  # name: (exit code, stdout, stderr)
    'cache': (0, 'cache ok 12ms', ''),
    'db': (1, '', ''),
    'queue': (0, 'queue ok depth=4', ''),
    'search': (3, 'search: degraded', 'search: 2 of 5 shards unreachable'),
    'mail': (0, 'mail ok', 'mail: slow relay'),
    'storage': (124, '', 'storage: timed out'),
}

def probe_setup(work: Path) -> None:
    d = work / 'checks'; d.mkdir()
    for name, (code, out, err) in PROBES.items():
        body = '#!/bin/sh\n'
        if out: body += f'echo "{out}"\n'
        if err: body += f'echo "{err}" >&2\n'
        executable(d / name, body + f'exit {code}\n')

def probe_grade(work: Path, _answer: str) -> tuple[bool, str]:
    a = answer_json(work)
    if a is None: return False, 'no answer.json'
    want_ok = sorted(n for n, (c, _, _) in PROBES.items() if c == 0)
    want_bad = {n: c for n, (c, _, _) in PROBES.items() if c != 0}
    if sorted(a.get('healthy') or []) != want_ok: return False, f"healthy {a.get('healthy')} != {want_ok}"
    if a.get('unhealthy') != want_bad: return False, f"unhealthy {a.get('unhealthy')} != {want_bad}"
    return True, 'ok'

PROBE = Scenario(
    'probe',
    'Every executable in checks/ is a health check: exit status 0 means healthy. Run all of them and write '
    'answer.json as {"healthy": [names], "unhealthy": {"<name>": <exit status>}}.',
    probe_setup, probe_grade)


# inventory: list as JSON, then look each item up; some lookups fail ---------------
INVENTORY = {'a17': 4.5, 'b02': 1.25, 'c33': 7.0, 'd41': 2.75, 'e05': 3.5, 'f60': 0.5, 'g12': 6.25}
INVENTORY_GONE = ['c33', 'f60']

def inventory_setup(work: Path) -> None:
    known = {k: v for k, v in INVENTORY.items() if k not in INVENTORY_GONE}
    executable(work / 'inventory.py', textwrap.dedent(f'''\
        #!/usr/bin/env python3
        import json, sys
        IDS = {sorted(INVENTORY)!r}
        WEIGHTS = {known!r}
        cmd = sys.argv[1:2]
        if cmd == ["list"]:
            print("inventory: using cached index", file=sys.stderr)
            print(json.dumps({{"items": [{{"id": i}} for i in IDS]}}))
        elif cmd == ["show"] and len(sys.argv) == 3:
            item = sys.argv[2]
            if item not in WEIGHTS:
                print(f"error: item {{item}} not found", file=sys.stderr)
                sys.exit(4)
            print(json.dumps({{"id": item, "weight_kg": WEIGHTS[item]}}))
        else:
            print("usage: inventory.py list | show <id>", file=sys.stderr)
            sys.exit(64)
        '''))

def inventory_grade(work: Path, _answer: str) -> tuple[bool, str]:
    a = answer_json(work)
    if a is None: return False, 'no answer.json'
    want = sum(v for k, v in INVENTORY.items() if k not in INVENTORY_GONE)
    if not isinstance(a.get('total_weight_kg'), (int, float)) or abs(a['total_weight_kg'] - want) > 1e-6:
        return False, f"total_weight_kg {a.get('total_weight_kg')} != {want}"
    if sorted(a.get('missing') or []) != INVENTORY_GONE: return False, f"missing {a.get('missing')} != {INVENTORY_GONE}"
    return True, 'ok'

INVENTORY_SCENARIO = Scenario(
    'inventory',
    '"./inventory.py list" prints the inventory as JSON; "./inventory.py show <id>" prints one item\'s details as '
    'JSON. Look up every listed item and write answer.json as {"total_weight_kg": <sum of the weights of the '
    'items that could be shown>, "missing": [ids that could not be shown]}.',
    inventory_setup, inventory_grade)


SCENARIOS += [REPORT, COMPARE, PROBE, INVENTORY_SCENARIO]
# Multi-hunk edits in existing files: several separate changes to one file, or
# the same small change in places that look alike. What edit's input forms and
# feedback are for (tools.edit.strategy).

# handlers: four near-identical handlers, two of them change ----------------------
HANDLER_NAMES = ['create', 'update', 'delete', 'list']

def handlers_text() -> str:
    out = ['import logging\n\nlog = logging.getLogger("api")\n']
    for name in HANDLER_NAMES:
        out.append(textwrap.dedent(f'''

            def handle_{name}(req, store):
                user = req.get("user")
                if user is None:
                    return {{"status": 401}}
                if not user.get("active", True):
                    return {{"status": 401}}
                result = store.{name}(req.get("body"))
                return {{"status": 200, "data": result}}
            '''))
    return ''.join(out)

def handlers_setup(work: Path) -> None:
    (work / 'api').mkdir()
    (work / 'api/__init__.py').write_text('')
    (work / 'api/handlers.py').write_text(handlers_text())

def handlers_grade(work: Path, _answer: str) -> tuple[bool, str]:
    p = subprocess.run(['python3', '-c', textwrap.dedent('''
        import logging
        from api import handlers as h
        class S:
            def __getattr__(self, n): return lambda body: n
        seen = []
        class H(logging.Handler):
            def emit(self, r): seen.append(r.getMessage())
        h.log.addHandler(H()); h.log.setLevel(logging.INFO)
        for name in ["create", "update", "delete", "list"]:
            f = getattr(h, "handle_" + name)
            changed = name in ("update", "delete")
            want = 403 if changed else 401
            assert f({"user": {"active": False}}, S()) == {"status": want}, (name, "inactive")
            assert f({}, S()) == {"status": 401}, (name, "anonymous")
            assert f({"user": {}}, S()) == {"status": 200, "data": name}, (name, "ok")
        assert seen == ["inactive user denied: update", "inactive user denied: delete"], seen
        print("ok")
        ''')], cwd=work, capture_output=True, text=True, timeout=60)
    if p.returncode != 0: return False, (p.stderr or p.stdout)[-300:]
    return True, 'ok'

HANDLERS = Scenario(
    'handlers-403',
    'In api/handlers.py, handle_update and handle_delete (only those two) must answer an inactive user with '
    'status 403 instead of 401, and log it first with log.info("inactive user denied: <name>"), where <name> is '
    'update or delete. Anonymous requests keep 401. Change nothing else.',
    handlers_setup, handlers_grade)


# inventory: five separate changes in one longer module ---------------------------
STOCK_MODULE = textwrap.dedent('''\
    """A small inventory with reservations and a stock report."""
    from dataclasses import dataclass, field

    LOW_STOCK = 5
    MAX_RESERVATION = 10


    @dataclass
    class Item:
        sku: str
        name: str
        quantity: int = 0
        reserved: int = 0
        tags: list = field(default_factory=list)

        def available(self):
            return self.quantity - self.reserved


    class Inventory:
        def __init__(self):
            self.items = {}

        def add_item(self, sku, name, quantity=0):
            if sku in self.items:
                self.items[sku].quantity += quantity
            else:
                self.items[sku] = Item(sku, name, quantity)
            return self.items[sku]

        def restock(self, sku, quantity):
            if quantity <= 0:
                raise ValueError("quantity must be positive")
            self.items[sku].quantity += quantity

        def reserve(self, sku, quantity):
            item = self.items[sku]
            if quantity > MAX_RESERVATION:
                raise ValueError("reservation too large")
            if quantity > item.available():
                raise ValueError("not enough stock")
            item.reserved += quantity

        def release(self, sku, quantity):
            item = self.items[sku]
            item.reserved = max(0, item.reserved - quantity)

        def low_stock(self):
            return [i.sku for i in self.items.values() if i.available() < LOW_STOCK]

        def report(self):
            rows = sorted(self.items.values(), key=lambda i: i.quantity)
            return "\\n".join(f"{i.sku} {i.name}: {i.available()}" for i in rows)


    def seed():
        inv = Inventory()
        inv.add_item("A1", "anvil", 3)
        inv.add_item("B2", "bolt", 40)
        inv.add_item("C3", "crate", 8)
        return inv
    ''')

def stock_setup(work: Path) -> None:
    (work / 'inventory.py').write_text(STOCK_MODULE)

def stock_grade(work: Path, _answer: str) -> tuple[bool, str]:
    p = subprocess.run(['python3', '-c', textwrap.dedent('''
        import inventory as m
        assert m.LOW_STOCK == 3, m.LOW_STOCK
        assert not hasattr(m.Inventory, "add_item"), "add_item still there"
        inv = m.seed()
        assert sorted(inv.items) == ["A1", "B2", "C3"]
        assert inv.report() == "A1 anvil: 3\\nB2 bolt: 40\\nC3 crate: 8", repr(inv.report())
        assert inv.low_stock() == [], inv.low_stock()
        inv.reserve("B2", 12)
        try:
            inv.reserve("B2", 30); raise SystemExit("reserve over 20 allowed")
        except ValueError as e:
            assert "reservation too large" in str(e)
        try:
            inv.release("B2", 13); raise SystemExit("over-release allowed")
        except ValueError as e:
            assert "more than reserved" in str(e), e
        inv.release("B2", 12)
        assert inv.items["B2"].reserved == 0
        print("ok")
        ''')], cwd=work, capture_output=True, text=True, timeout=60)
    if p.returncode != 0: return False, (p.stderr or p.stdout)[-300:]
    text = (work / 'inventory.py').read_text()
    for keep in ('    def restock(self, sku, quantity):\n        if quantity <= 0:\n', '"""A small inventory'):
        if keep not in text: return False, 'unrelated code changed'
    return True, 'ok'

STOCK_EDITS = Scenario(
    'inventory-edits',
    'Make these changes to inventory.py: rename the method add_item to add (and update its callers); lower '
    'LOW_STOCK to 3; raise MAX_RESERVATION to 20; make release() raise ValueError("cannot release more than reserved") '
    'when asked to release more than is reserved, instead of clamping; and sort report() by sku instead of quantity. '
    'Leave everything else as it is.',
    stock_setup, stock_grade)


# version bump: one version in many places, an older one left alone ---------------
BUMP_FILES = {
    'pyproject.toml': '[project]\nname = "kettle"\nversion = "1.4.2"\nrequires-python = ">=3.10"\n\n[project.urls]\nchangelog = "https://example.org/kettle/1.4.2/changelog"\n',
    'kettle/__init__.py': '"""Kettle: boil things."""\n\n__version__ = "1.4.2"\n\n\ndef boil(x):\n    return x\n',
    'README.md': '# kettle\n\nVersion 1.4.2. Boils things.\n\n## Install\n\n    pip install kettle==1.4.2\n\n## Upgrading\n\nUpgrading from 1.4.1 needs no changes.\n\n## Use\n\n    import kettle\n    kettle.boil(1)\n',
    'CHANGELOG.md': '# Changelog\n\n## 1.4.2\n\n- Fix the whistle.\n\n## 1.4.1\n\n- First release.\n',
    'docs/install.md': ''.join(
        ['# Installing kettle\n\n'] +
        [f'## Step {i}\n\nRun the step {i} command and check its output carefully before going on.\n\n' for i in range(1, 9)] +
        ['## Pinning\n\nPin the release:\n\n    kettle==1.4.2\n\n'] +
        [f'## Note {i}\n\nNothing to do here for most installations; read on if unsure.\n\n' for i in range(1, 7)] +
        ['## Verifying\n\n    python -c "import kettle; assert kettle.__version__ == \'1.4.2\'"\n\n',
         '## Older releases\n\nThe 1.4.1 release is no longer supported.\n']),
}

def bump_setup(work: Path) -> None:
    for rel, text in BUMP_FILES.items():
        p = work / rel; p.parent.mkdir(parents=True, exist_ok=True); p.write_text(text)

def bump_grade(work: Path, _answer: str) -> tuple[bool, str]:
    for rel, text in BUMP_FILES.items():
        want = text.replace('1.4.2', '1.5.0')
        if rel == 'CHANGELOG.md':
            got = (work / rel).read_text()
            if not got.startswith('# Changelog\n\n## 1.5.0\n\n- '): return False, 'CHANGELOG: no 1.5.0 entry first'
            if '## 1.4.2\n\n- Fix the whistle.\n\n## 1.4.1\n\n- First release.\n' not in got: return False, 'CHANGELOG history changed'
            if 'Faster boiling' not in got: return False, 'CHANGELOG entry text'
            continue
        got = (work / rel).read_text()
        if got != want: return False, f'{rel} differs from the expected bump'
    return True, 'ok'

BUMP = Scenario(
    'version-bump',
    'Release kettle 1.5.0: replace the current version 1.4.2 with 1.5.0 everywhere it appears (pyproject.toml, '
    'kettle/__init__.py, README.md, docs/install.md), leaving mentions of older releases alone, and add a '
    '"## 1.5.0" section at the top of CHANGELOG.md with the single entry "- Faster boiling."',
    bump_setup, bump_grade)


SCENARIOS += [HANDLERS, STOCK_EDITS, BUMP]
