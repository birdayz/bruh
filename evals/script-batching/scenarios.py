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
