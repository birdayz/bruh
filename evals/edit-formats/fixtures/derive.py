"""Regenerate the derived fixtures from their sources: python3 fixtures/derive.py

cobra_args_crlf.go    cobra_args.go with CRLF line endings (a Windows checkout).
friction_trailing.py  friction_run.py with trailing whitespace on some lines (legacy code).
"""

from pathlib import Path

HERE = Path(__file__).resolve().parent

src = (HERE / "cobra_args.go").read_text()
(HERE / "cobra_args_crlf.go").write_bytes(src.replace("\n", "\r\n").encode())

# line (exact, without newline) -> trailing whitespace to add
TRAILING = {
    "def merge(base, extra):": " ",
    "    for k, v in extra.items():": "    ",
    "        else:": " ",
    '    if frag.startswith("re:"):': "  ",
    "    return frag in text": "\t",
    "def grade(case, script, files, exit_code, stderr, wall):": " ",
    '    row = {"id": case["id"], "category": case["category"], "wall_s": wall}': "   ",
    "    ok = True": " ",
}
lines = (HERE / "friction_run.py").read_text().split("\n")
seen = set()
for i, line in enumerate(lines):
    if line in TRAILING and line not in seen:
        lines[i] = line + TRAILING[line]
        seen.add(line)
missing = set(TRAILING) - seen
assert not missing, missing
(HERE / "friction_trailing.py").write_text("\n".join(lines))
