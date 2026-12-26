#!/usr/bin/env python3
"""The citations in the proofs: every model definition says which code it models.

    proofs/citations.py check
        The four rules below. Fails on a violation.
    proofs/citations.py names
        Prints a Lean file that fails to elaborate unless every `Bruh.` name written in
        backticks in docs/, proofs/README.md and AGENTS.md is a declaration.
    proofs/citations.py drift [REV] [--since BASE]
        The citations whose lines differ between the cited commit and REV (default HEAD);
        with --since, only the ones REV changed after BASE. Never fails.
    proofs/citations.py move REV
        Cite REV instead: shifts every line number to where its lines are in REV, lists the
        citations whose lines changed on the way, and writes cited-at.

A citation is a path, a colon and lines: `file.rs:10`, `file.rs:10-20`, `file.rs:10-20, 40`.
The numbers are lines of the commit named in proofs/cited-at. A path may leave out `crates/`,
and may be a bare file name when one file has that name or the Lean file has already named
the full path.

  1. A `def`, `structure`, `inductive` or `abbrev` has a doc comment directly above it that
     cites code or says `Proof-side`.
  2. A citation names a file of the cited commit and lines that file has.
  3. A line range is never bare: `120-140` is written `file.rs:120-140`, with a file of a
     kind rule 2 can check. (A single bare line number cannot be told from any other
     number: nothing checks or moves it.)
  4. Bruh/Check.lean imports every module under Bruh/, so the axiom check covers it.

See proofs/README.md.
"""

import bisect
import os
import re
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
PIN_FILE = HERE / "cited-at"

RANGE = r"\d+(?:-\d+)?"
# A path, and after a colon the lines cited in it. A path with directories and no lines is a
# mention: it says which file a later bare name means.
PATH = re.compile(
    r"(?<![\w./-])((?:[\w.-]+/)*[\w.-]+\.(?:rs|md|tla|toml|proto|ts|js))"
    rf"(?::({RANGE}(?:,\s*{RANGE}(?![\w/-]*\.\w|\w))*))?"
)
# A range of lines; bare when it is not part of a citation.
LINES = re.compile(r"(?<![\w./-])\d+-\d+(?![\w-])")
DEFINITION = re.compile(
    r"^(?:@\[[^\]]*\]\s*)?(?:(?:private|protected|noncomputable|partial|unsafe|nonrec)\s+)*"
    r"(?:def|structure|inductive|abbrev)\s"
)
CITES = re.compile(r"\.(rs|md):[0-9]|Proof-side")
# A declaration's name as the specs write it.
NAME = re.compile(r"`(Bruh(?:\.[A-Za-z_][\w']*)+)`")


def git(*args, check=True):
    done = subprocess.run(["git", "-C", str(REPO), *args], capture_output=True, text=True)
    if check and done.returncode != 0:
        sys.exit(f"git {' '.join(args)}: {done.stderr.strip()}")
    return done


def commit(rev):
    """The full name of a commit this clone has."""
    done = git("rev-parse", "--verify", "--quiet", f"{rev}^{{commit}}", check=False)
    if done.returncode != 0:
        sys.exit(f"commit {rev} is not in this clone; fetch it: git fetch origin {rev}")
    return done.stdout.strip()


def lean_files():
    return sorted((HERE / "Bruh").rglob("*.lean"))


def shown(path):
    return str(path.relative_to(REPO))


def line_starts(text):
    return [0] + [found.end() for found in re.finditer(r"\n", text)]


class Tree:
    """The files of one commit."""

    def __init__(self, rev):
        self.rev = commit(rev)
        self.files = set(git("ls-tree", "-r", "--name-only", self.rev).stdout.splitlines())
        self.lengths = {}

    def resolve(self, path, recent):
        """The file a cited path names, or why it names none."""
        for candidate in (path, "crates/" + path):
            if candidate in self.files:
                return candidate, None
        matches = [name for name in self.files if name.endswith("/" + path)]
        if len(matches) == 1:
            return matches[0], None
        for earlier in reversed(recent):
            if earlier in matches:
                return earlier, None
        if matches:
            return None, f"{len(matches)} files are called {path}; name the full path first"
        return None, "no such file at the cited commit"

    def length(self, name):
        if name not in self.lengths:
            text = git("show", f"{self.rev}:{name}").stdout
            self.lengths[name] = text.count("\n") + (1 if text and not text.endswith("\n") else 0)
        return self.lengths[name]


class Citation:
    def __init__(self, line, match, name, error):
        self.line = line  # in the Lean file
        self.text = " ".join(match.group(0).split())
        self.name = name  # the cited file, or None with `error`
        self.error = error
        self.span = match.span()  # in the Lean file's text
        self.numbers = [  # (offset in the Lean file, text, first line, last line)
            (match.start(2) + found.start(), found.group(0), int(found.group(1)),
             int(found.group(2) or found.group(1)))
            for found in re.finditer(r"(\d+)(?:-(\d+))?", match.group(2))
        ]

    @property
    def spans(self):
        return [(first, last) for _, _, first, last in self.numbers]


def citations(text, tree):
    """The citations of one Lean file, in order."""
    starts = line_starts(text)
    recent = []
    for match in PATH.finditer(text):
        if match.group(2) is None and "/" not in match.group(1):
            continue
        name, error = tree.resolve(match.group(1), recent)
        if name:
            recent.append(name)
        if match.group(2) is not None:
            yield Citation(bisect.bisect_right(starts, match.start()), match, name, error)


def uncited_definitions(text):
    """Definitions whose own doc comment neither cites code nor says Proof-side."""
    doc, in_doc, fresh = "", False, False
    for number, line in enumerate(text.splitlines(), 1):
        if in_doc or line.startswith("/--"):
            doc = doc + "\n" + line if in_doc else line
            if "-/" not in line:
                in_doc = True
                continue
            in_doc, fresh = False, True
            # What follows the comment on its last line is the definition, if anything does.
            line = line.split("-/", 1)[1].lstrip()
            if not line:
                continue
        if fresh and re.fullmatch(r"@\[[^\]]*\]\s*", line):
            continue
        if DEFINITION.match(line) and not (fresh and CITES.search(doc)):
            yield number, line.strip()
        fresh = False


def bare_ranges(text, cited):
    """(line, text) of every range of lines that no citation holds."""
    starts = line_starts(text)
    held = [citation.span for citation in cited]
    for match in LINES.finditer(text):
        if not any(first <= match.start() < last for first, last in held):
            yield bisect.bisect_right(starts, match.start()), match.group(0)


def unreachable_modules():
    """Modules under Bruh/ that Bruh/Check.lean does not import, directly or not."""
    paths = {
        ".".join(path.relative_to(HERE).with_suffix("").parts): path for path in lean_files()
    }
    seen, todo = set(), ["Bruh.Check"]
    while todo:
        name = todo.pop()
        if name in seen or name not in paths:
            continue
        seen.add(name)
        todo += re.findall(r"^import\s+(Bruh\.[\w.]+)", paths[name].read_text(), re.M)
    return sorted(set(paths) - seen)


def check():
    tree = Tree(PIN_FILE.read_text().strip())
    problems = []
    definitions = total = 0
    for path in lean_files():
        text = path.read_text()
        definitions += sum(1 for line in text.splitlines() if DEFINITION.match(line))
        for number, line in uncited_definitions(text):
            problems.append(
                f"{shown(path)}:{number}: no citation (file.rs:LINE) and not marked "
                f"Proof-side: {line}"
            )
        cited = list(citations(text, tree))
        total += len(cited)
        for citation in cited:
            if citation.error:
                problems.append(
                    f"{shown(path)}:{citation.line}: {citation.text}: {citation.error}"
                )
                continue
            length = tree.length(citation.name)
            if not all(1 <= first <= last <= length for first, last in citation.spans):
                problems.append(
                    f"{shown(path)}:{citation.line}: {citation.text}: {citation.name} has "
                    f"{length} lines at the cited commit"
                )
        for number, lines in bare_ranges(text, cited):
            problems.append(
                f"{shown(path)}:{number}: {lines}: a line range without a file this check "
                f"reads (.rs, .md); write file.rs:{lines}"
            )
    for name in unreachable_modules():
        problems.append(f"{name} is not imported by Bruh.Check, so its axioms are not checked")
    if problems:
        print("\n".join(problems), file=sys.stderr)
        sys.exit(f"citations: {len(problems)} problems")
    print(
        f"citations: {definitions} definitions cite their code or are proof-side; "
        f"{total} citations name lines of {tree.rev[:8]}"
    )


def names():
    """Lean source that elaborates only if every declaration the prose names exists."""
    prose = [*sorted((REPO / "docs").rglob("*.md")), HERE / "README.md", REPO / "AGENTS.md"]
    found = set()
    for path in prose:
        for name in NAME.findall(path.read_text()):
            # `Bruh.Loop.Inbox` names a module, which has a file; anything else, a declaration.
            if not HERE.joinpath(*name.split(".")).with_suffix(".lean").exists():
                found.add(name)
    areas = sorted(path.stem for path in (HERE / "Bruh").glob("*.lean"))
    print("".join(f"import Bruh.{area}\n" for area in areas))
    print("-- An unknown name here is a theorem that the specs or the README still cite.")
    print("def cited : List Lean.Name := [")
    print("".join(f"  ``{name},\n" for name in sorted(found)) + "]")


class Changes:
    """What changed in the cited files between the cited commit and another one."""

    def __init__(self, pin, to):
        self.pin, self.to = pin, commit(to)
        self.hunks = {}

    def of(self, name):
        """(first old line, old lines, new lines, their text) per changed run.

        None if the file is gone. A run with no old lines was inserted after the line it
        names.
        """
        if name not in self.hunks:
            if git("cat-file", "-e", f"{self.to}:{name}", check=False).returncode != 0:
                self.hunks[name] = None
                return None
            # Whatever the user's git is configured to show, this reads a plain unified diff
            # with no context: one run per change.
            diff = git(
                "diff", "-U0", "--inter-hunk-context=0", "--no-renames", "--no-ext-diff",
                "--no-textconv", "--no-color", self.pin, self.to, "--", name,
            ).stdout
            runs = []
            for line in diff.splitlines():
                header = re.match(r"@@ -(\d+)(?:,(\d+))? \+\d+(?:,(\d+))? @@", line)
                if header:
                    old, olds, news = header.groups()
                    runs.append((int(old), int(olds or 1), int(news or 1), []))
                elif runs and line.startswith("+"):
                    runs[-1][3].append(line[1:])
            self.hunks[name] = [(old, olds, news, tuple(text)) for old, olds, news, text in runs]
        return self.hunks[name]

    def touching(self, cited):
        """The runs that changed the cited lines; "gone" if the file is."""
        hunks = self.of(cited.name)
        if hunks is None:
            return "gone"
        found = []
        for old, olds, news, text in hunks:
            for first, last in cited.spans:
                # Lines inserted after `old` are inside a span only between two of its lines.
                if olds == 0:
                    inside = first <= old < last
                else:
                    inside = old <= last and first <= old + olds - 1
                if inside:
                    found.append((old, olds, news, text))
                    break
        return found

    def moved(self, line, name):
        """Where a line is in the other commit, counting the runs that end above it."""
        shift = 0
        for old, olds, news, _ in self.of(name):
            if (old if olds == 0 else old + olds - 1) < line:
                shift += news - olds
        return line + shift


def drift(to, since):
    tree = Tree(PIN_FILE.read_text().strip())
    now = Changes(tree.rev, to)
    before = Changes(tree.rev, since) if since else None
    total, old, found = 0, 0, []
    for path in lean_files():
        for cited in citations(path.read_text(), tree):
            total += 1
            if cited.error:
                continue
            changed = now.touching(cited)
            if not changed:
                continue
            # Old news only if BASE had made these very changes to the cited lines.
            if before and before.touching(cited) == changed:
                old += 1
                continue
            what = "is gone" if changed == "gone" else "changed in the cited lines"
            found.append((shown(path), cited.line, f"{cited.text}: {cited.name} {what}"))
    for file, line, message in found:
        print(f"{file}:{line}: {message}")
    summary = (
        f"citations: {len(found) + old} of {total} cite lines that changed between "
        f"{tree.rev[:8]} and {to}"
    )
    if before:
        summary += f"; {len(found)} of them after {since}"
    print(summary)
    if os.environ.get("GITHUB_ACTIONS") == "true" and found:
        github(found, summary)


def github(found, summary):
    """The same report as annotations and as the job's summary."""
    for file, line, message in found[:10]:
        print(f"::notice file={file},line={line},title=Cited code changed::{message}")
    target = os.environ.get("GITHUB_STEP_SUMMARY")
    if not target:
        return
    with open(target, "a", encoding="utf-8") as out:
        out.write("### Proofs: cited code changed\n\n")
        out.write("Read each model definition against the code it cites (proofs/README.md).\n\n")
        out.write("| model | cites |\n|---|---|\n")
        for file, line, message in found:
            out.write(f"| `{file}:{line}` | {message} |\n")
        out.write(f"\n{summary}\n")


def move(to):
    tree = Tree(PIN_FILE.read_text().strip())
    target = Tree(to)
    changes = Changes(tree.rev, target.rev)
    reread, rewritten = [], {}
    for path in lean_files():
        text = path.read_text()
        edits = []
        for cited in citations(text, tree):
            if cited.error:
                # Nothing is written: the numbers mean something only where `check` passes.
                sys.exit(f"{shown(path)}:{cited.line}: {cited.text}: {cited.error}")
            changed = changes.touching(cited)
            if changed == "gone":
                reread.append(f"{shown(path)}:{cited.line}: {cited.text}: {cited.name} is gone")
                continue
            if changed:
                reread.append(
                    f"{shown(path)}:{cited.line}: {cited.text}: the cited lines changed"
                )
            length = target.length(cited.name)
            for offset, written, first, last in cited.numbers:
                # A changed range keeps its length and starts where its first line would be.
                start = max(1, min(changes.moved(first, cited.name), length))
                end = max(start, min(start + last - first, length))
                new = str(start) if "-" not in written else f"{start}-{end}"
                if new != written:
                    edits.append((offset, len(written), new))
        for offset, size, new in sorted(edits, reverse=True):
            text = text[:offset] + new + text[offset + size:]
        if edits:
            rewritten[path] = text
    for path, text in rewritten.items():
        path.write_text(text)
    PIN_FILE.write_text(target.rev + "\n")
    print("\n".join(reread))
    print(
        f"citations: now at {target.rev[:8]}; {len(reread)} to read again, their numbers are "
        f"a guess"
    )


def main(args):
    command, rest = (args[0], args[1:]) if args else ("", [])
    since = None
    if command == "drift" and "--since" in rest[:-1]:
        at = rest.index("--since")
        since = rest[at + 1]
        del rest[at:at + 2]
    if command == "check" and not rest:
        check()
    elif command == "names" and not rest:
        names()
    elif command == "drift" and len(rest) <= 1 and "--since" not in rest:
        drift(rest[0] if rest else "HEAD", since)
    elif command == "move" and len(rest) == 1:
        move(rest[0])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
