"""Edit formats: how each one shows the file, what it asks for, and how it applies.

Each format is a ``Format`` with

* ``view(path, text)``: the file as that format expects to show it to the model,
* ``instructions``: the format's rules, adapted from its own documentation,
* ``apply(path, text, answer) -> str``: the reference applier. It raises
  ``EditError(kind, message)`` when the answer cannot be applied; ``message`` is
  what the agent loop would show the model.

Appliers are all-or-nothing here: a failure leaves the file unchanged, so a retry
always starts from the original file.
"""

from __future__ import annotations

import json
import re
import sys
import zlib
from dataclasses import dataclass
from pathlib import Path
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent / "vendor"))
import aider  # noqa: E402

FENCE = "```"


class EditError(Exception):
    """An answer that cannot be applied. ``kind`` is a failure class:

    malformed, no_match, ambiguous, overlap, anchor_mismatch, out_of_range.
    """

    def __init__(self, kind: str, message: str):
        super().__init__(message)
        self.kind = kind
        self.message = message


@dataclass(frozen=True)
class Format:
    name: str
    title: str
    instructions: str
    view: Callable[[str, str], str]
    apply: Callable[[str, str, str], str]


# ---------------------------------------------------------------- shared helpers


def file_block(path: str, body: str) -> str:
    if body and not body.endswith("\n"):
        body += "\n"
    return f'<file path="{path}">\n{body}</file>'


def raw_view(path: str, text: str) -> str:
    return file_block(path, text)


def split_lines(text: str) -> list[str]:
    """Lines without their \\n (a \\r stays). A trailing newline adds no line."""
    lines = text.split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    return lines


def join_lines(lines: list[str], had_final_newline: bool = True) -> str:
    out = "\n".join(lines)
    return out + "\n" if (lines and had_final_newline) else out


def is_crlf(lines: list[str]) -> bool:
    return bool(lines) and sum(line.endswith("\r") for line in lines) * 2 > len(lines)


def strip_outer_fence(answer: str) -> str:
    """Drop one Markdown fence around the whole answer, if there is exactly that."""
    lines = answer.strip("\n").split("\n")
    if len(lines) >= 2 and lines[0].lstrip().startswith(FENCE) and lines[-1].strip().startswith(FENCE):
        return "\n".join(lines[1:-1]) + "\n"
    return answer


COMMON = """Edit the file below as the task says. Do not call any tools and do not explain:
reply with only the edit, in the format described here. The edit is applied
mechanically to the file exactly as shown, and the result must be exactly the
file the task asks for, byte for byte: keep everything the task does not ask you
to change (indentation, blank lines, comments, trailing whitespace) as it is.
"""


# ------------------------------------------------- (1) exact string replacement


STR_REPLACE_RULES = """Format: exact string replacement, as JSON (the arguments of an `edit` tool).

Reply with one JSON object:

{"edits": [{"old": "<exact text from the file>", "new": "<replacement text>"}, ...]}

- `old` is copied exactly from the file, including indentation and line breaks.
  It must occur exactly once in the file, unless you set "replace_all": true on
  that edit, which replaces every occurrence. Use the smallest text that is
  unique: add just enough surrounding text to make it unique.
- `new` is identical to `old` apart from what you mean to change.
- Several changes to the file go in one `edits` array. Every `old` is matched
  against the original file (not against the result of an earlier edit), and
  edits must not overlap.
- Use JSON string escapes: \\n for a newline, \\t for a tab, \\" for a quote.
"""


def parse_json_answer(answer: str):
    text = strip_outer_fence(answer).strip()
    try:
        return json.loads(text)
    except ValueError:
        pass
    start, end = text.find("{"), text.rfind("}")
    if start >= 0 and end > start:
        try:
            return json.loads(text[start : end + 1])
        except ValueError as e:
            raise EditError("malformed", f"bad arguments: the answer is not valid JSON ({e})")
    raise EditError("malformed", "bad arguments: the answer is not a JSON object")


def apply_str_replace(path: str, content: str, answer: str) -> str:
    """bruh's `edit` tool (crates/core/src/tools/edit.rs), error texts included."""
    args = parse_json_answer(answer)
    if isinstance(args, list):
        args = {"edits": args}
    if not isinstance(args, dict):
        raise EditError("malformed", "bad arguments: expected an object")
    if isinstance(args.get("edits"), str):
        try:
            args["edits"] = json.loads(args["edits"])
        except ValueError as e:
            raise EditError("malformed", f"bad arguments: {e}")
    batched = args.get("edits") is not None
    if batched:
        edits = args["edits"]
        if not isinstance(edits, list) or not edits:
            raise EditError("malformed", "bad arguments: `edits` is empty")
    elif "old" in args and "new" in args:
        edits = [args]
    else:
        raise EditError("malformed", "bad arguments: need `old` and `new`, or `edits`")

    def at(i):
        return f"edits[{i}]: " if batched else ""

    spans = []
    for i, e in enumerate(edits):
        if not isinstance(e, dict) or not isinstance(e.get("old"), str) or not isinstance(e.get("new"), str):
            raise EditError("malformed", f"bad arguments: {at(i)}needs string `old` and `new`")
        old, new = e["old"], e["new"]
        if old == "":
            raise EditError("malformed", f"{at(i)}old is empty; use `write` to replace a whole file")
        if old == new:
            raise EditError("malformed", f"{at(i)}old and new are identical")
        hits, pos = [], content.find(old)
        while pos >= 0:
            hits.append(pos)
            pos = content.find(old, pos + len(old))
        if not hits:
            raise EditError("no_match", f"{at(i)}{path}: `old` not found")
        if len(hits) > 1 and not e.get("replace_all"):
            raise EditError(
                "ambiguous",
                f"{at(i)}{path}: `old` matches {len(hits)} times; add context to make it unique or set replace_all",
            )
        spans += [(h, h + len(old), i) for h in hits]
    spans.sort()
    for (_a0, a1, ai), (b0, _b1, bi) in zip(spans, spans[1:]):
        if b0 < a1:
            raise EditError(
                "overlap",
                f"{path}: edits[{ai}] and edits[{bi}] overlap; the result would depend on which was applied first",
            )
    out = content
    for start, end, i in reversed(spans):
        out = out[:start] + edits[i]["new"] + out[end:]
    return out


# ------------------------------------------------- (2) Codex apply_patch (V4A)


APPLY_PATCH_RULES = """Format: apply_patch.

Your patch language is a stripped-down, file-oriented diff format designed to be
easy to parse and safe to apply. You can think of it as a high-level envelope:

*** Begin Patch
[ one or more file sections ]
*** End Patch

Within that envelope, you get a sequence of file operations.
You MUST include a header to specify the action you are taking.
Each operation starts with one of three headers:

*** Add File: <path> - create a new file. Every following line is a + line (the initial contents).
*** Delete File: <path> - remove an existing file. Nothing follows.
*** Update File: <path> - patch an existing file in place (optionally with a rename).

An update is one or more hunks, each introduced by @@ (optionally followed by a
hunk header such as a class or function line). Within a hunk each line starts with
' ' (context), '-' (removed) or '+' (added).

For context before and after each change:
- By default, show 3 lines of code immediately above and 3 lines immediately below
  each change. If a change is within 3 lines of a previous change, do NOT duplicate
  the first change's context_after lines in the second change's context_before lines.
- If 3 lines of context is insufficient to uniquely identify the snippet of code
  within the file, use the @@ operator to indicate the class or function to which
  the snippet belongs. For instance, we might have:

@@ class BaseClass
 [3 lines of pre-context]
-[old_code]
+[new_code]
 [3 lines of post-context]

Example patch:

*** Begin Patch
*** Update File: src/app.py
@@ def greet():
-print("Hi")
+print("Hello, world!")
*** End Patch

It is important to remember:
- You must include a header with your intended action (Add/Delete/Update)
- You must prefix new lines with + even when creating a new file
- Use the file path exactly as given.
"""

_V4A_UNEXPECTED = (
    "Unexpected line found in update hunk: '{}'. Every line should start with "
    "' ' (context line), '+' (added line), or '-' (removed line)"
)


class _Chunk:
    def __init__(self, change_context=None):
        self.change_context = change_context
        self.old_lines: list[str] = []
        self.new_lines: list[str] = []
        self.context_idx: list[tuple[int, int]] = []
        self.is_end_of_file = False

    def empty(self):
        return not self.old_lines and not self.new_lines

    def context(self, line):
        self.context_idx.append((len(self.old_lines), len(self.new_lines)))
        self.old_lines.append(line)
        self.new_lines.append(line)


def v4a_parse(patch: str) -> list[tuple]:
    """Port of codex-rs/apply-patch parser.rs + streaming_parser.rs (lenient mode).

    Returns hunks: ("add", path, contents) | ("delete", path) | ("update", path, move, chunks).
    """
    lines = patch.strip().splitlines()
    lines = [line[:-1] if line.endswith("\r") else line for line in lines]

    def boundaries(ls):
        first = ls[0].strip() if ls else None
        last = ls[-1].strip() if ls else None
        if first == "*** Begin Patch" and last == "*** End Patch":
            return ls
        if first != "*** Begin Patch":
            raise EditError("malformed", "invalid patch: The first line of the patch must be '*** Begin Patch'")
        raise EditError("malformed", "invalid patch: The last line of the patch must be '*** End Patch'")

    try:
        lines = boundaries(lines)
    except EditError:
        if len(lines) >= 4 and lines[0] in ("<<EOF", "<<'EOF'", '<<"EOF"') and lines[-1].endswith("EOF"):
            lines = boundaries(lines[1:-1])
        else:
            raise

    hunks: list = []
    state = {"mode": "not_started", "hunk_line": 0}

    def err(msg, n):
        return EditError("malformed", f"invalid hunk at line {n}, {msg}")

    def ensure_update_not_empty(line, n):
        if hunks and hunks[-1][0] == "update":
            chunks = hunks[-1][3]
            if not chunks and state["mode"] == "update":
                raise err(f"Update file hunk for path '{hunks[-1][1]}' is empty", state["hunk_line"])
            if chunks and chunks[-1].empty():
                if line == "*** End Patch":
                    raise err("Update hunk does not contain any lines", n)
                raise err(_V4A_UNEXPECTED.format(line), n)

    def headers(trimmed, n):
        if trimmed == "*** End Patch":
            ensure_update_not_empty(trimmed, n)
            state["mode"] = "ended"
            return True
        for marker, kind in (("*** Add File: ", "add"), ("*** Delete File: ", "delete"), ("*** Update File: ", "update")):
            if trimmed.startswith(marker):
                ensure_update_not_empty(trimmed, n)
                p = trimmed[len(marker) :]
                hunks.append({"add": ["add", p, ""], "delete": ["delete", p], "update": ["update", p, None, []]}[kind])
                state["mode"] = kind
                if kind == "update":
                    state["hunk_line"] = n
                return True
        return False

    bad_header = (
        "'{}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', "
        "'*** Delete File: {{path}}', '*** Update File: {{path}}'"
    )
    for n, line in enumerate(lines, 1):
        trimmed = line.strip()
        mode = state["mode"]
        if mode == "not_started":
            if trimmed != "*** Begin Patch":
                raise EditError("malformed", "invalid patch: The first line of the patch must be '*** Begin Patch'")
            state["mode"] = "started"
        elif mode in ("started", "delete"):
            if not headers(trimmed, n):
                raise err(bad_header.format(trimmed), n)
        elif mode == "add":
            if headers(trimmed, n):
                continue
            if line.startswith("+"):
                hunks[-1][2] += line[1:] + "\n"
                continue
            raise err(bad_header.format(trimmed), n)
        elif mode == "update":
            update_line = line.rstrip()
            if headers(update_line, n):
                continue
            move, chunks = hunks[-1][2], hunks[-1][3]
            if chunks and chunks[-1].is_end_of_file:
                if update_line == "":
                    continue
                if update_line != "@@" and not update_line.startswith("@@ "):
                    raise err(f"Expected update hunk to start with a @@ context marker, got: '{line}'", n)
            if not chunks and move is None and update_line.startswith("*** Move to: "):
                hunks[-1][2] = update_line[len("*** Move to: ") :]
                continue
            if (update_line == "@@" or update_line.startswith("@@ ")) and chunks and chunks[-1].empty():
                raise err(_V4A_UNEXPECTED.format(line), n)
            if update_line == "@@":
                chunks.append(_Chunk())
                continue
            if update_line.startswith("@@ "):
                chunks.append(_Chunk(update_line[3:]))
                continue
            if update_line == "*** End of File":
                if chunks and chunks[-1].empty():
                    raise err("Update hunk does not contain any lines", n)
                if chunks:
                    chunks[-1].is_end_of_file = True
                continue
            if line == "" or line[0] in " +-":
                if not chunks:
                    chunks.append(_Chunk())
                if line == "":
                    chunks[-1].context("")
                elif line[0] == " ":
                    chunks[-1].context(line[1:])
                elif line[0] == "+":
                    chunks[-1].new_lines.append(line[1:])
                else:
                    chunks[-1].old_lines.append(line[1:])
                continue
            if chunks and not chunks[-1].empty():
                raise err(f"Expected update hunk to start with a @@ context marker, got: '{line}'", n)
            raise err(_V4A_UNEXPECTED.format(line), n)
        elif mode == "ended":
            if trimmed:
                raise EditError("malformed", "invalid patch: The last line of the patch must be '*** End Patch'")
    if state["mode"] != "ended":
        raise EditError("malformed", "invalid patch: The last line of the patch must be '*** End Patch'")
    return [tuple(h) for h in hunks]


_PUNCT = {
    **{c: "-" for c in "\u2010\u2011\u2012\u2013\u2014\u2015\u2212"},
    **{c: "'" for c in "\u2018\u2019\u201a\u201b"},
    **{c: '"' for c in "\u201c\u201d\u201e\u201f"},
    **{c: " " for c in "\u00a0\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u202f\u205f\u3000"},
}


def seek_sequence(lines: list[str], pattern: list[str], start: int, eof: bool):
    """Port of codex-rs/apply-patch/src/seek_sequence.rs: the first match at or after start,
    trying exact, then trailing-whitespace-insensitive, then trimmed, then trimmed with
    typographic punctuation folded to ASCII. No uniqueness check."""
    if not pattern:
        return start
    if len(pattern) > len(lines):
        return None
    search_start = max(len(lines) - len(pattern), start) if eof else start
    last = len(lines) - len(pattern)

    def normalise(s):
        return "".join(_PUNCT.get(c, c) for c in s.strip())

    for key in (lambda s: s, lambda s: s.rstrip(), lambda s: s.strip(), normalise):
        pat = [key(p) for p in pattern]
        for i in range(search_start, last + 1):
            if all(key(lines[i + j]) == pat[j] for j in range(len(pattern))):
                return i
    return None


def _source_lines(contents: str):
    """codex text_file.rs SourceFile::parse: [text, ending] pairs; the first ending is preferred."""
    out, start, i, preferred = [], 0, 0, None
    while i < len(contents):
        c = contents[i]
        if c == "\r" and contents[i + 1 : i + 2] == "\n":
            ending, n = "\r\n", 2
        elif c == "\r":
            ending, n = "\r", 1
        elif c == "\n":
            ending, n = "\n", 1
        else:
            i += 1
            continue
        preferred = preferred or ending
        out.append([contents[start:i], ending])
        i += n
        start = i
    if start < len(contents):
        out.append([contents[start:], None])
    return out, preferred or "\n"


def v4a_update(path: str, contents: str, chunks: list[_Chunk]) -> str:
    """Port of codex file_update.rs compute_replacements + text_file.rs apply_replacements:
    context lines keep their original text and endings, new lines get the preferred ending."""
    source, preferred = _source_lines(contents)
    original = [t for t, _ in source]
    replacements, line_index = [], 0
    for chunk in chunks:
        if chunk.change_context is not None:
            idx = seek_sequence(original, [chunk.change_context], line_index, False)
            if idx is None:
                raise EditError("no_match", f"Failed to find context '{chunk.change_context}' in {path}")
            line_index = idx + 1
        if not chunk.old_lines:
            replacements.append((len(original), 0, list(chunk.new_lines)))
            continue
        pattern, new_slice = chunk.old_lines, chunk.new_lines
        found = seek_sequence(original, pattern, line_index, chunk.is_end_of_file)
        if found is None and pattern and pattern[-1] == "":
            pattern = pattern[:-1]
            if new_slice and new_slice[-1] == "":
                new_slice = new_slice[:-1]
            found = seek_sequence(original, pattern, line_index, chunk.is_end_of_file)
        if found is None:
            raise EditError("no_match", f"Failed to find expected lines in {path}:\n" + "\n".join(chunk.old_lines))
        old_start = new_start = 0
        for oc, nc in chunk.context_idx:
            if oc >= len(pattern) or nc >= len(new_slice):
                break
            if old_start != oc or new_start != nc:
                replacements.append((found + old_start, oc - old_start, list(new_slice[new_start:nc])))
            old_start, new_start = oc + 1, nc + 1
        if old_start != len(pattern) or new_start != len(new_slice):
            replacements.append((found + old_start, len(pattern) - old_start, list(new_slice[new_start:])))
        line_index = found + len(pattern)
    replacements.sort(key=lambda r: r[0])
    new_lines, src_i = [], 0
    for start, old_len, seg in replacements:
        new_lines += source[src_i:start]
        new_lines += [[t, preferred] for t in seg]
        src_i = max(src_i, start + old_len)
    new_lines += source[src_i:]
    return "".join(t + (e if e is not None else preferred) for t, e in new_lines)


def _same_path(a: str, b: str) -> bool:
    a, b = a.strip().removeprefix("./"), b.strip().removeprefix("./")
    return a == b or a.endswith("/" + b) or b.endswith("/" + a)


def extract_v4a(answer: str) -> str:
    """The harness takes the patch out of a text reply: first Begin to last End marker."""
    lines = answer.split("\n")
    starts = [i for i, line in enumerate(lines) if line.strip() == "*** Begin Patch"]
    ends = [i for i, line in enumerate(lines) if line.strip() == "*** End Patch"]
    if starts and ends and ends[-1] > starts[0]:
        return "\n".join(lines[starts[0] : ends[-1] + 1])
    return answer


def apply_v4a(path: str, content: str, answer: str) -> str:
    hunks = v4a_parse(extract_v4a(answer))
    if not hunks:
        raise EditError("malformed", "No files were modified.")
    result = content
    for h in hunks:
        if not _same_path(h[1], path):
            raise EditError("malformed", f"the patch names {h[1]}, which does not exist (the file is {path})")
        if h[0] == "add":
            result = h[2]
        elif h[0] == "delete":
            raise EditError("malformed", f"the patch deletes {path}")
        else:
            if h[2] is not None and not _same_path(h[2], path):
                raise EditError("malformed", f"the patch moves {path} to {h[2]}")
            result = v4a_update(path, result, h[3])
    return result


# ------------------------------------------------- (3) unified diff (aider udiff)


UDIFF_RULES = """Format: unified diff.

Return edits similar to unified diffs that `diff -U0` would produce, in a
fenced ```diff block.

Make sure you include the first 2 lines with the file paths.
Don't include timestamps with the file paths.

Start each hunk of changes with a `@@ ... @@` line.
Don't include line numbers like `diff -U0` does.
The user's patch tool doesn't need them.

The user's patch tool needs CORRECT patches that apply cleanly against the current
contents of the file!
Think carefully and make sure you include and mark all lines that need to be
removed or changed as `-` lines.
Make sure you mark all new or modified lines with `+`.
Don't leave out any lines or the diff patch won't apply correctly.

Indentation matters in the diffs!

Start a new hunk for each section of the file that needs changes.

Only output hunks that specify changes with `+` or `-` lines.
Skip any hunks that are entirely unchanging ` ` lines.

Output hunks in whatever order makes the most sense.
Hunks don't need to be in any particular order.

When editing a function, method, loop, etc use a hunk to replace the *entire* code
block. Delete the entire existing version with `-` lines and then add a new,
updated version with `+` lines. This will help you generate correct code and
correct diffs.

To move code within a file, use 2 hunks: 1 to delete it from its current
location, 1 to insert it in the new location.

Example:

```diff
--- mathweb/flask/app.py
+++ mathweb/flask/app.py
@@ ... @@
-class MathWeb:
+import sympy
+
+class MathWeb:
```
"""


def as_aider_io(apply):
    """aider reads files and replies as text with universal newlines (CRLF becomes LF).
    It would write LF back; here a CRLF file is written back as CRLF, as bruh would."""

    def wrapped(path: str, content: str, answer: str) -> str:
        crlf = "\r\n" in content and is_crlf(split_lines(content))
        if not crlf:
            return apply(path, content, answer)
        out = apply(path, content.replace("\r\n", "\n"), answer.replace("\r\n", "\n"))
        return out.replace("\r\n", "\n").replace("\n", "\r\n")

    wrapped.__doc__ = apply.__doc__
    return wrapped


@as_aider_io
def apply_udiff(path: str, content: str, answer: str) -> str:
    """aider's UnifiedDiffCoder.get_edits/apply_edits on one file, all-or-nothing.

    Harness leniency: a reply with `--- ` headers but no ```diff fence is fenced
    before parsing (aider itself would find no edits in it).
    """
    if FENCE + "diff" not in answer and re.search(r"^--- ", answer, re.M):
        body = strip_outer_fence(answer)
        answer = FENCE + "diff\n" + body + ("" if body.endswith("\n") else "\n") + FENCE + "\n"
    raw = list(aider.find_diffs(answer))
    if not raw:
        raise EditError("malformed", "No edits found: reply with a fenced unified diff.")
    seen, uniq = set(), []
    for _p, hunk in raw:
        hunk = aider.normalize_hunk(hunk)
        if not hunk:
            continue
        key = "".join(hunk)
        if key in seen:
            continue
        seen.add(key)
        uniq.append(hunk)
    if not uniq:
        raise EditError("malformed", "The diff has no hunks with + or - lines.")
    errors, kinds = [], []
    for hunk in uniq:
        original, _ = aider.hunk_to_before_after(hunk)
        try:
            new = aider.udiff_do_replace(path, content, hunk)
        except aider.SearchTextNotUnique:
            errors.append(aider.not_unique_error.format(path=path, original=original, num_lines=len(original.splitlines())))
            kinds.append("ambiguous")
            continue
        if not new:
            errors.append(aider.no_match_error.format(path=path, original=original, num_lines=len(original.splitlines())))
            kinds.append("no_match")
            continue
        content = new
    if errors:
        raise EditError(kinds[0], "\n\n".join(errors) + "\nNo hunks were applied; the file is unchanged.")
    return content


# ------------------------------------------------- (4) aider SEARCH/REPLACE blocks


SEARCH_REPLACE_RULES = """Format: SEARCH/REPLACE blocks.

Every *SEARCH/REPLACE block* must use this format:
1. The *FULL* file path alone on a line, verbatim. No bold asterisks, no quotes around it, no escaping of characters, etc.
2. The opening fence and code language, eg: ```python
3. The start of search block: <<<<<<< SEARCH
4. A contiguous chunk of lines to search for in the existing source code
5. The dividing line: =======
6. The lines to replace into the source code
7. The end of the replace block: >>>>>>> REPLACE
8. The closing fence: ```

Use the *FULL* file path, as shown to you by the user.

Every *SEARCH* section must *EXACTLY MATCH* the existing file content, character
for character, including all comments, docstrings, etc.

*SEARCH/REPLACE* blocks will *only* replace the first match occurrence.
Including multiple unique *SEARCH/REPLACE* blocks if needed.
Include enough lines in each SEARCH section to uniquely match each set of lines
that need to change.

Keep *SEARCH/REPLACE* blocks concise.
Break large *SEARCH/REPLACE* blocks into a series of smaller blocks that each
change a small portion of the file.
Include just the changing lines, and a few surrounding lines if needed for uniqueness.
Do not include long runs of unchanging lines in *SEARCH/REPLACE* blocks.

To move code within a file, use 2 *SEARCH/REPLACE* blocks: 1 to delete it from its
current location, 1 to insert it in the new location.

Example:

mathweb/flask/app.py
```python
<<<<<<< SEARCH
from flask import Flask
=======
import math
from flask import Flask
>>>>>>> REPLACE
```

ONLY EVER RETURN CODE IN A *SEARCH/REPLACE BLOCK*!
"""


@as_aider_io
def apply_search_replace(path: str, content: str, answer: str) -> str:
    """aider's EditBlockCoder.get_edits/apply_edits on one file, all-or-nothing.

    Blocks apply in order, each to the result of the previous one (as aider does).
    Harness leniency: a block with no filename line is taken to be for this file.
    """
    if not answer.endswith("\n"):
        answer += "\n"
    try:
        blocks = list(aider.find_original_update_blocks(answer, aider.DEFAULT_FENCE, [path]))
    except ValueError as e:
        if "Bad/missing filename" not in str(e):
            raise EditError("malformed", str(e.args[0]))
        try:
            blocks = list(aider.find_original_update_blocks(path + "\n" + answer, aider.DEFAULT_FENCE, [path]))
        except ValueError as e2:
            raise EditError("malformed", str(e2.args[0]))
    blocks = [b for b in blocks if b[0] is not None]
    if not blocks:
        raise EditError("malformed", "No SEARCH/REPLACE blocks found.")
    failed = []
    for _fname, original, updated in blocks:
        new = aider.editblock_do_replace(path, content, original, updated, aider.DEFAULT_FENCE)
        if not new:
            failed.append((original, updated, content))
            continue
        content = new
    if failed:
        res = f"# {len(failed)} SEARCH/REPLACE {'block' if len(failed) == 1 else 'blocks'} failed to match!\n"
        for original, updated, current in failed:
            res += (
                f"\n## SearchReplaceNoExactMatch: This SEARCH block failed to exactly match lines in {path}\n"
                f"<<<<<<< SEARCH\n{original}=======\n{updated}>>>>>>> REPLACE\n\n"
            )
            similar = aider.find_similar_lines(original, current)
            if similar:
                res += f"Did you mean to match some of these actual lines from {path}?\n\n{FENCE}\n{similar}\n{FENCE}\n\n"
            if updated and updated in current:
                res += f"Are you sure you need this SEARCH/REPLACE block?\nThe REPLACE lines are already in {path}!\n\n"
        res += (
            "The SEARCH section must exactly match an existing block of lines including all white"
            " space, comments, indentation, docstrings, etc\n"
            "No blocks were applied; the file is unchanged. Reply with all blocks again.\n"
        )
        raise EditError("no_match", res)
    return content


# ------------------------------------------------- (5) line-number ranges


def numbered_view(path: str, text: str) -> str:
    lines = split_lines(text)
    width = len(str(max(len(lines), 1)))
    return file_block(path, "".join(f"{i:>{width}}|{line}\n" for i, line in enumerate(lines, 1)))


LINE_RANGE_RULES = """Format: line-number edits.

The file is shown with a line number before each line, as `N|content`. The
`N|` prefix is not part of the file.

Reply with one or more edit blocks:

edit A:B
<replacement lines, verbatim, without line numbers>
end_edit

replaces lines A through B (inclusive) with the lines in between. An empty body
deletes lines A..B. To insert without replacing anything:

insert N
<new lines>
end_edit

inserts after line N (insert 0 inserts before the first line).

- All line numbers refer to the file exactly as shown above, even when you send
  several blocks; blocks must not overlap.
- Replacement lines are written exactly as they should appear in the file,
  including their indentation.
"""

_LR_HEAD = re.compile(r"^\s*(?:edit\s+(\d+)\s*:\s*(\d+)|insert\s+(\d+))\s*$")


def parse_line_blocks(answer: str, head: re.Pattern, end: str):
    lines = strip_outer_fence(answer).split("\n")
    blocks, i = [], 0
    while i < len(lines):
        m = head.match(lines[i])
        if not m:
            i += 1
            continue
        body, i = [], i + 1
        while i < len(lines) and lines[i].strip() != end:
            body.append(lines[i])
            i += 1
        if i >= len(lines):
            raise EditError("malformed", f"block `{m.group(0).strip()}` has no closing `{end}` line")
        blocks.append((m, body))
        i += 1
    if not blocks:
        raise EditError("malformed", "no edit blocks found")
    return blocks


def splice(path: str, content: str, ops: list[tuple[int, int, list[str], str]]) -> str:
    """Apply (start, end, body, label) line ops (0-based, end exclusive) to content.

    Line-oriented, so new lines take the file's line ending (CRLF files stay CRLF).
    """
    lines = split_lines(content)
    crlf = is_crlf(lines)
    order = sorted(range(len(ops)), key=lambda k: (ops[k][0], ops[k][1], k))
    for k1, k2 in zip(order, order[1:]):
        a, b = ops[k1], ops[k2]
        if b[0] < a[1] or (b[0] == a[0] and a[1] > a[0] and b[1] > b[0]):
            raise EditError("overlap", f"`{a[3]}` and `{b[3]}` overlap; every block refers to the original file")
    out, cursor = [], 0
    for k in order:
        start, end, body, _label = ops[k]
        out += lines[cursor:start]
        out += [line + "\r" if crlf and not line.endswith("\r") else line for line in body]
        cursor = max(cursor, end)
    out += lines[cursor:]
    return join_lines(out, content.endswith("\n") or not content)


def apply_line_range(path: str, content: str, answer: str) -> str:
    n = len(split_lines(content))
    ops = []
    for m, body in parse_line_blocks(answer, _LR_HEAD, "end_edit"):
        label = m.group(0).strip()
        if m.group(3) is not None:
            k = int(m.group(3))
            if not 0 <= k <= n:
                raise EditError("out_of_range", f"`{label}`: the file has {n} lines")
            ops.append((k, k, body, label))
        else:
            a, b = int(m.group(1)), int(m.group(2))
            if not 1 <= a <= b <= n:
                raise EditError("out_of_range", f"`{label}`: need 1 <= A <= B <= {n}")
            ops.append((a - 1, b, body, label))
    return splice(path, content, ops)


# ------------------------------------------------- (6) hash-anchored lines


def line_hash(line: str) -> str:
    return format(zlib.crc32(line.rstrip("\r").encode("utf-8")) & 0xFF, "02x")


def hashline_view(path: str, text: str) -> str:
    return file_block(path, "".join(f"{i}:{line_hash(line)}|{line}\n" for i, line in enumerate(split_lines(text), 1)))


HASHLINE_RULES = """Format: hash-anchored line edits.

The file is shown with an anchor before each line, as `N:hh|content`: N is the
line number and hh a two-character hash of that line's content. The `N:hh|`
prefix is not part of the file. Edits name lines by their anchor (`N:hh`), and an
edit whose anchor does not match the file is rejected, so copy anchors exactly.

Reply with one or more operations:

replace N:hh
<new lines>
end

replace N:hh..M:hh
<new lines>
end

insert_after N:hh
<new lines>
end

insert_before N:hh
<new lines>
end

delete N:hh..M:hh

- `replace` replaces the anchored line, or the inclusive range of lines from the
  first anchor to the second, with the lines in between. `delete` removes them
  (`delete N:hh` removes one line) and has no body and no `end`.
- New lines are written exactly as they should appear in the file, including
  indentation, without anchors.
- All anchors refer to the file exactly as shown above, even when you send
  several operations; operations must not overlap.
"""

_ANCHOR = r"(\d+):([0-9a-fA-F]{2})"
_HL_HEAD = re.compile(
    rf"^\s*(replace|delete|insert_after|insert_before)\s+{_ANCHOR}(?:\s*\.\.\s*{_ANCHOR})?\s*$"
)


def apply_hashline(path: str, content: str, answer: str) -> str:
    lines = split_lines(content)
    n = len(lines)

    def resolve(num, h, label):
        k = int(num)
        if not 1 <= k <= n:
            raise EditError("out_of_range", f"`{label}`: line {k} does not exist (the file has {n} lines)")
        if line_hash(lines[k - 1]) != h.lower():
            near = [
                f"{j}:{line_hash(lines[j - 1])}|{lines[j - 1].rstrip(chr(13))}"
                for j in range(max(1, k - 2), min(n, k + 2) + 1)
            ]
            raise EditError(
                "anchor_mismatch",
                f"`{label}`: anchor {k}:{h} does not match the file; around line {k} the anchors are:\n"
                + "\n".join(near),
            )
        return k

    src = strip_outer_fence(answer).split("\n")
    ops, i = [], 0
    while i < len(src):
        m = _HL_HEAD.match(src[i])
        if not m:
            i += 1
            continue
        op, label = m.group(1), m.group(0).strip()
        a = resolve(m.group(2), m.group(3), label)
        b = resolve(m.group(4), m.group(5), label) if m.group(4) else a
        if b < a:
            raise EditError("out_of_range", f"`{label}`: the range ends before it starts")
        if op == "delete":
            ops.append((a - 1, b, [], label))
            i += 1
            continue
        if op.startswith("insert") and m.group(4):
            raise EditError("malformed", f"`{label}`: insert takes one anchor")
        body, i = [], i + 1
        while i < len(src) and src[i].strip() != "end":
            body.append(src[i])
            i += 1
        if i >= len(src):
            raise EditError("malformed", f"`{label}` has no closing `end` line")
        i += 1
        if op == "replace":
            ops.append((a - 1, b, body, label))
        elif op == "insert_after":
            ops.append((a, a, body, label))
        else:
            ops.append((a - 1, a - 1, body, label))
    if not ops:
        raise EditError("malformed", "no operations found")
    return splice(path, content, ops)


# ------------------------------------------------- (7) whole-file rewrite


WHOLE_RULES = """Format: whole file.

Reply with the complete new content of the file, inside the same wrapper it is
shown in:

<file path="PATH">
...every line of the updated file...
</file>
"""


def apply_whole(path: str, content: str, answer: str) -> str:
    m = re.search(r"<file[^>\n]*>\n(.*)</file>", answer, re.S)
    if m:
        return m.group(1)
    body = strip_outer_fence(answer)
    if not body.strip():
        raise EditError("malformed", "empty answer")
    return body if body.endswith("\n") else body + "\n"


FORMATS: dict[str, Format] = {
    f.name: f
    for f in [
        Format("str_replace", "exact old/new (bruh edit, JSON)", STR_REPLACE_RULES, raw_view, apply_str_replace),
        Format("apply_patch", "Codex apply_patch (V4A)", APPLY_PATCH_RULES, raw_view, apply_v4a),
        Format("udiff", "unified diff (aider udiff)", UDIFF_RULES, raw_view, apply_udiff),
        Format("search_replace", "aider SEARCH/REPLACE", SEARCH_REPLACE_RULES, raw_view, apply_search_replace),
        Format("line_range", "line-number ranges", LINE_RANGE_RULES, numbered_view, apply_line_range),
        Format("hashline", "hash-anchored lines", HASHLINE_RULES, hashline_view, apply_hashline),
        Format("whole", "whole-file rewrite", WHOLE_RULES, raw_view, apply_whole),
    ]
}


def prompt(fmt: Format, path: str, text: str, instruction: str) -> str:
    return f"{COMMON}\n{fmt.instructions}\nThe file:\n\n{fmt.view(path, text)}\n\nTask: {instruction}\n"


def retry_prompt(err: EditError) -> str:
    return (
        "Applying your edit failed:\n\n"
        f"{err.message}\n\n"
        "The file is unchanged (still exactly as shown above). Reply with a corrected "
        "edit for the same task, in the same format, again with only the edit.\n"
    )


def normalize_loose(text: str) -> str:
    return "\n".join(line.rstrip() for line in text.split("\n")).rstrip("\n")


def grade(expected: str, result: str) -> str:
    """exact | whitespace (equal modulo trailing whitespace and line endings) | wrong_content."""
    if result == expected:
        return "exact"
    if normalize_loose(result) == normalize_loose(expected):
        return "whitespace"
    return "wrong_content"
