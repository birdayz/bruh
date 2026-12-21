"""The corpus: one instruction per case and the exact file it must produce.

Each case edits one fixture. `ops` build the expected file from the original, and
every op checks how often its text occurs, so a fixture that drifts fails loudly
(test_formats.py) instead of silently changing what a case means:

  ("r", old, new)           old occurs exactly once; replace it
  ("all", old, new, n)      old occurs exactly n times; replace all
  ("nth", old, new, k, n)   old occurs exactly n times; replace the k-th (1-based)
  ("fn", callable)          any other transformation of the whole text
"""

from pathlib import Path

FIXTURES = Path(__file__).resolve().parent / "fixtures"

# Where each fixture claims to live: the path the model is told.
PATHS = {
    "friction_run.py": "evals/script-friction/run.py",
    "friction_trailing.py": "tools/legacy/friction_run.py",
    "requests_sessions.py": "src/requests/sessions.py",
    "cobra_command.go": "command.go",
    "cobra_args.go": "args.go",
    "cobra_args_crlf.go": "args.go",
    "gradlew.bat": "gradlew.bat",
    "edit.rs": "crates/core/src/tools/edit.rs",
    "bootstrap.js": "crates/script/src/bootstrap.js",
    "diff-view.tsx": "crates/web/ui/src/components/diff-view.tsx",
    "pages.yml": ".github/workflows/pages.yml",
    "prometheus-kubernetes.yml": "documentation/examples/prometheus-kubernetes.yml",
    "justfile": "justfile",
    "segmentio.Makefile": "Makefile",
    "context.md": "docs/specs/context.md",
    "messages_de.yml": "config/locales/de.yml",
}


def _cut_from(marker, keep=""):
    def f(t):
        assert t.count(marker) == 1, marker
        return t[: t.index(marker)] + keep

    return f


def _cut_between(start, end):
    """Remove from the start of `start` up to (not including) `end`."""

    def f(t):
        assert t.count(start) == 1 and t.count(end) == 1, (start, end)
        i, j = t.index(start), t.index(end)
        assert i < j
        return t[:i] + t[j:]

    return f


C = []


def case(id, file, category, instruction, *ops):
    C.append({"id": id, "file": file, "category": category, "instruction": instruction, "ops": list(ops)})


# ---------------------------------------------------------------- Python (bruh eval)

case("py-const", "friction_run.py", "single-line",
     "Change the TIMEOUT constant from 120 to 300.",
     ("r", "TIMEOUT = 120\n", "TIMEOUT = 300\n"))

case("py-rename-option", "friction_run.py", "multi-hunk",
     "Rename the `--workers` command-line option to `--jobs` and change its default from 6 to 8. "
     "Update the place that reads `args.workers` accordingly.",
     ("r", 'ap.add_argument("--workers", type=int, default=6)', 'ap.add_argument("--jobs", type=int, default=8)'),
     ("r", "futures.ThreadPoolExecutor(args.workers)", "futures.ThreadPoolExecutor(args.jobs)"))

case("py-except-clause", "friction_run.py", "indentation",
     "In `run_case`, right after the `except subprocess.TimeoutExpired:` clause and its body, add another "
     "clause `except OSError as e:` whose body is `exit_code, stderr = None, f\"spawn failed: {e}\"`.",
     ("r", '            exit_code, stderr = None, "timeout"\n',
      '            exit_code, stderr = None, "timeout"\n'
      '        except OSError as e:\n'
      '            exit_code, stderr = None, f"spawn failed: {e}"\n'))

case("py-insert-function", "friction_run.py", "insert",
     "Insert this function between `matches` and `main`, with two blank lines before and after it:\n\n"
     "def truncate(text, limit=1500):\n"
     '    """The last `limit` characters of `text`, or all of it."""\n'
     "    if text is None:\n"
     '        return ""\n'
     "    return text[-limit:]\n",
     ("r", "    return frag in text\n\n\ndef main():",
      "    return frag in text\n\n\ndef truncate(text, limit=1500):\n"
      '    """The last `limit` characters of `text`, or all of it."""\n'
      "    if text is None:\n"
      '        return ""\n'
      "    return text[-limit:]\n\n\ndef main():"))

case("py-delete-block", "friction_run.py", "delete",
     "In `main`, delete the `if args.verbose and r[\"verdict\"] != \"pass\":` statement together with its body. "
     "Change nothing else (leave the `--verbose` option in place).",
     ("r", '        if args.verbose and r["verdict"] != "pass":\n'
      '            print("    " + (r.get("output") or r.get("detail") or "").replace("\\n", "\\n    ")[:1200])\n', ""))

# ---------------------------------------------------------------- trailing whitespace traps

case("tw-rename-param", "friction_trailing.py", "trailing-ws",
     "In `merge`, rename the parameter `base` to `target` (all four uses in that function). "
     "Keep every other character on those lines, including trailing whitespace, unchanged.",
     ("r", "def merge(base, extra): \n", "def merge(target, extra): \n"),
     ("r", "isinstance(base.get(k), dict)", "isinstance(target.get(k), dict)"),
     ("r", "merge(base[k], v)", "merge(target[k], v)"),
     ("r", "            base[k] = v", "            target[k] = v"))

case("tw-edit-ws-line", "friction_trailing.py", "trailing-ws",
     "In `matches`, change the prefix `\"re:\"` to `\"regex:\"` and the slice `frag[3:]` to `frag[6:]`. "
     "Keep every other character on those lines, including trailing whitespace, unchanged.",
     ("r", '    if frag.startswith("re:"):  \n', '    if frag.startswith("regex:"):  \n'),
     ("r", "re.search(frag[3:], text)", "re.search(frag[6:], text)"))

case("tw-docstring", "friction_trailing.py", "trailing-ws",
     "Add the docstring `\"\"\"Grade one case's result against its expectation.\"\"\"` as the first line of the body of "
     "`grade` (indented like the body). Keep the existing lines, including trailing whitespace, unchanged.",
     ("r", "def grade(case, script, files, exit_code, stderr, wall): \n",
      "def grade(case, script, files, exit_code, stderr, wall): \n"
      '    """Grade one case\'s result against its expectation."""\n'))

# ---------------------------------------------------------------- requests (Python, 920 lines)

case("req-similar-docstring", "requests_sessions.py", "near-duplicate",
     "In the docstring of `Session.patch` only, change the line "
     "`object to send in the body of the :class:`Request`.` to "
     "`object to send in the body of the PATCH :class:`Request`.` (other docstrings have the same line; leave them).",
     ("nth", "            object to send in the body of the :class:`Request`.\n",
      "            object to send in the body of the PATCH :class:`Request`.\n", 4, 4))

case("req-replace-all", "requests_sessions.py", "multi-occurrence",
     "Change every `kwargs.setdefault(\"allow_redirects\", True)` in the file to "
     "`kwargs.setdefault(\"allow_redirects\", self.follow_redirects)`.",
     ("all", 'kwargs.setdefault("allow_redirects", True)', 'kwargs.setdefault("allow_redirects", self.follow_redirects)', 2))

case("req-default-param", "requests_sessions.py", "near-duplicate",
     "In `merge_setting` (not `merge_hooks`), change the default of `dict_class` from `OrderedDict` to `dict`.",
     ("r", "    request_setting: Any, session_setting: Any, dict_class: type = OrderedDict\n",
      "    request_setting: Any, session_setting: Any, dict_class: type = dict\n"))

case("req-insert-method", "requests_sessions.py", "insert",
     "Insert this method into `Session` between `__exit__` and `prepare_request`, separated from each by one blank line:\n\n"
     "    def __repr__(self) -> str:\n"
     '        return f"<Session adapters={list(self.adapters)}>"\n',
     ("r", "        self.close()\n\n    def prepare_request",
      "        self.close()\n\n    def __repr__(self) -> str:\n"
      '        return f"<Session adapters={list(self.adapters)}>"\n\n    def prepare_request'))

case("req-delete-eof", "requests_sessions.py", "delete",
     "Delete the module-level `session()` function at the end of the file, together with the blank lines before it, "
     "so the file ends right after the last line of `__setstate__` (with a final newline).",
     ("fn", _cut_from("\n\n\ndef session() -> Session:", "\n")))

case("req-deep-message", "requests_sessions.py", "single-line",
     "In `get_adapter`, change the error message to "
     "`f\"No connection adapter is mounted for {url!r}; mounted prefixes: {list(self.adapters)}\"`.",
     ("r", 'raise InvalidSchema(f"No connection adapters were found for {url!r}")',
      'raise InvalidSchema(f"No connection adapter is mounted for {url!r}; mounted prefixes: {list(self.adapters)}")'))

case("req-rewrite-body", "requests_sessions.py", "block-rewrite",
     "Rewrite the body of `mount` after its docstring to exactly these lines:\n\n"
     "        self.adapters[prefix] = adapter\n"
     "        ordered = sorted(self.adapters.items(), key=lambda kv: len(kv[0]), reverse=True)\n"
     "        self.adapters = OrderedDict(ordered)\n",
     ("r", "        self.adapters[prefix] = adapter\n"
      "        keys_to_move = [k for k in self.adapters if len(k) < len(prefix)]\n\n"
      "        for key in keys_to_move:\n"
      "            self.adapters[key] = self.adapters.pop(key)\n",
      "        self.adapters[prefix] = adapter\n"
      "        ordered = sorted(self.adapters.items(), key=lambda kv: len(kv[0]), reverse=True)\n"
      "        self.adapters = OrderedDict(ordered)\n"))

# ---------------------------------------------------------------- cobra command.go (Go, 2067 lines, tabs)

case("go-deep-message", "cobra_command.go", "long-file",
     "In `ValidateRequiredFlags`, replace the `return fmt.Errorf(...)` line with "
     "`return fmt.Errorf(\"required flag(s) not set: %s\", strings.Join(missingFlagNames, \", \"))`.",
     ("r", '\t\treturn fmt.Errorf(`required flag(s) "%s" not set`, strings.Join(missingFlagNames, `", "`))\n',
      '\t\treturn fmt.Errorf("required flag(s) not set: %s", strings.Join(missingFlagNames, ", "))\n'))

case("go-loopvar-similar", "cobra_command.go", "near-duplicate",
     "In `HasAvailableSubCommands` only, rename the loop variable `sub` to `child` (its declaration and its use). "
     "Other methods have identical loops; leave them.",
     ("r", "\tfor _, sub := range c.commands {\n\t\tif sub.IsAvailableCommand() {\n",
      "\tfor _, child := range c.commands {\n\t\tif child.IsAvailableCommand() {\n"))

case("go-insert-method", "cobra_command.go", "insert",
     "Insert this method right after the `HasParent` method, separated by one blank line before and after:\n\n"
     "// IsHidden reports whether the command is hidden from help output.\n"
     "func (c *Command) IsHidden() bool {\n"
     "\treturn c.Hidden\n"
     "}\n\n(The body is indented with one tab.)",
     ("r", "func (c *Command) HasParent() bool {\n\treturn c.parent != nil\n}\n",
      "func (c *Command) HasParent() bool {\n\treturn c.parent != nil\n}\n\n"
      "// IsHidden reports whether the command is hidden from help output.\n"
      "func (c *Command) IsHidden() bool {\n\treturn c.Hidden\n}\n"))

case("go-delete-method", "cobra_command.go", "delete",
     "Delete the `GlobalNormalizationFunc` method together with its doc comment and the blank line after it.",
     ("r", "// GlobalNormalizationFunc returns the global normalization function or nil if it doesn't exist.\n"
      "func (c *Command) GlobalNormalizationFunc() func(f *flag.FlagSet, name string) flag.NormalizedName {\n"
      "\treturn c.globNormFunc\n}\n\n", ""))

case("go-rename-local", "cobra_command.go", "rename",
     "Rename the local variable `missingFlagNames` to `missing` everywhere it is used.",
     ("all", "missingFlagNames", "missing", 5))

case("go-template-nth", "cobra_command.go", "near-duplicate",
     "In the `defaultUsageTemplate` string only (not in `defaultUsageFunc`), change the heading "
     "`Available Commands:` to `Commands:`.",
     ("nth", "Available Commands:", "Commands:", 1, 2))

case("go-print-similar", "cobra_command.go", "near-duplicate",
     "Change the body of `PrintErrln` to `fmt.Fprintln(c.ErrOrStderr(), i...)` (instead of calling `c.PrintErr`).",
     ("r", "\tc.PrintErr(fmt.Sprintln(i...))\n", "\tfmt.Fprintln(c.ErrOrStderr(), i...)\n"))

case("go-three-oneliners", "cobra_command.go", "multi-hunk",
     "In `HasPersistentFlags`, `HasLocalFlags` and `HasInheritedFlags` (but not `HasFlags`), call `HasAvailableFlags()` "
     "instead of `HasFlags()`.",
     ("r", "\treturn c.PersistentFlags().HasFlags()\n", "\treturn c.PersistentFlags().HasAvailableFlags()\n"),
     ("r", "\treturn c.LocalFlags().HasFlags()\n", "\treturn c.LocalFlags().HasAvailableFlags()\n"),
     ("r", "\treturn c.InheritedFlags().HasFlags()\n", "\treturn c.InheritedFlags().HasAvailableFlags()\n"))

case("go-rename-method", "cobra_command.go", "rename",
     "Rename the method `checkCommandGroups` to `validateCommandGroups` everywhere in the file, "
     "including its doc comment and every call.",
     ("all", "checkCommandGroups", "validateCommandGroups", 4))

# ---------------------------------------------------------------- cobra args.go (Go, small)

case("go-rename-type", "cobra_args.go", "rename",
     "Rename the type `PositionalArgs` to `ArgsValidator` everywhere in the file.",
     ("all", "PositionalArgs", "ArgsValidator", 9))

case("go-two-messages", "cobra_args.go", "near-duplicate",
     "In `MinimumNArgs` and `MaximumNArgs` only, change `arg(s)` to `argument(s)` in the error message. "
     "Leave `ExactArgs` and `RangeArgs` as they are.",
     ("r", '"requires at least %d arg(s), only received %d"', '"requires at least %d argument(s), only received %d"'),
     ("r", '"accepts at most %d arg(s), received %d"', '"accepts at most %d argument(s), received %d"'))

case("go-insert-func", "cobra_args.go", "insert",
     "Insert this function right after `ExactArgs`, separated by one blank line before and after:\n\n"
     "// AtMostOneArg returns an error if more than one arg is given.\n"
     "func AtMostOneArg(cmd *Command, args []string) error {\n"
     "\treturn MaximumNArgs(1)(cmd, args)\n"
     "}\n\n(The body is indented with one tab.)",
     ("r", "\t\tif len(args) != n {\n\t\t\treturn fmt.Errorf(\"accepts %d arg(s), received %d\", n, len(args))\n\t\t}\n\t\treturn nil\n\t}\n}\n",
      "\t\tif len(args) != n {\n\t\t\treturn fmt.Errorf(\"accepts %d arg(s), received %d\", n, len(args))\n\t\t}\n\t\treturn nil\n\t}\n}\n\n"
      "// AtMostOneArg returns an error if more than one arg is given.\n"
      "func AtMostOneArg(cmd *Command, args []string) error {\n\treturn MaximumNArgs(1)(cmd, args)\n}\n"))

case("go-delete-eof", "cobra_args.go", "delete",
     "Delete the deprecated `ExactValidArgs` function with its whole doc comment and the blank line before it, "
     "so the file ends with the closing brace of `MatchAll` (and a final newline).",
     ("fn", _cut_from("\n\n// ExactValidArgs returns an error", "\n")))

# ---------------------------------------------------------------- CRLF

case("crlf-go-message", "cobra_args_crlf.go", "crlf",
     "In `NoArgs`, change the `fmt.Errorf` call to `fmt.Errorf(\"%q accepts no arguments, got %q\", cmd.CommandPath(), args[0])`. "
     "The file uses CRLF line endings; keep them.",
     ("r", 'return fmt.Errorf("unknown command %q for %q", args[0], cmd.CommandPath())',
      'return fmt.Errorf("%q accepts no arguments, got %q", cmd.CommandPath(), args[0])'))

case("crlf-go-insert", "cobra_args_crlf.go", "crlf",
     "Insert this function right after `ArbitraryArgs`, separated by one blank line before and after:\n\n"
     "// AnyArgs is an alias of ArbitraryArgs.\n"
     "func AnyArgs(cmd *Command, args []string) error {\n"
     "\treturn ArbitraryArgs(cmd, args)\n"
     "}\n\n(The body is indented with one tab.) The file uses CRLF line endings; the new lines must use CRLF too.",
     ("r", "func ArbitraryArgs(cmd *Command, args []string) error {\r\n\treturn nil\r\n}\r\n",
      "func ArbitraryArgs(cmd *Command, args []string) error {\r\n\treturn nil\r\n}\r\n\r\n"
      "// AnyArgs is an alias of ArbitraryArgs.\r\nfunc AnyArgs(cmd *Command, args []string) error {\r\n"
      "\treturn ArbitraryArgs(cmd, args)\r\n}\r\n"))

case("crlf-bat-single", "gradlew.bat", "crlf",
     "Change the default JVM options to `\"-Xmx512m\" \"-Xms64m\"`. The file uses CRLF line endings; keep them.",
     ("r", 'set DEFAULT_JVM_OPTS="-Xmx64m" "-Xms64m"\r\n', 'set DEFAULT_JVM_OPTS="-Xmx512m" "-Xms64m"\r\n'))

case("crlf-bat-insert", "gradlew.bat", "crlf",
     "Right after the line `@rem Setup the command line`, insert the line "
     "`set GRADLE_OPTS=%GRADLE_OPTS% -Dfile.encoding=UTF-8`. The file uses CRLF line endings; the new line must too.",
     ("r", "@rem Setup the command line\r\n", "@rem Setup the command line\r\nset GRADLE_OPTS=%GRADLE_OPTS% -Dfile.encoding=UTF-8\r\n"))

case("crlf-bat-second", "gradlew.bat", "crlf",
     "The message `echo location of your Java installation. 1>&2` appears twice. In the second one only "
     "(the `:findJavaFromJavaHome` branch), change it to `echo location of your Java installation, without quotes. 1>&2`. "
     "The file uses CRLF line endings; keep them.",
     ("nth", "echo location of your Java installation. 1>&2\r\n",
      "echo location of your Java installation, without quotes. 1>&2\r\n", 2, 2))

# ---------------------------------------------------------------- Rust (bruh edit.rs, 1076 lines)

case("rs-message", "edit.rs", "single-line",
     "Extend the error reported when `old` is not found: after `not found`, append "
     "`; read the file again and copy the text exactly` (only the message text changes).",
     ("r", "`old` not found\"", "`old` not found; read the file again and copy the text exactly\""))

case("rs-rename-field", "edit.rs", "rename",
     "Rename the field `from` of struct `Span` to `edit`, updating every use of that field, and nothing else "
     "named `from` (not `from_str`, `from_value`, the closure parameter in `append_line_diff`, comments or strings).",
     ("r", "    from: usize,\n", "    edit: usize,\n"),
     ("r", "from: i,", "edit: i,"),
     ("r", "a.from,", "a.edit,"),
     ("r", "b.from\n", "b.edit\n"),
     ("r", "s.from == i", "s.edit == i"),
     ("r", "edits[s.from]", "edits[s.edit]"))

case("rs-insert-test", "edit.rs", "insert",
     "Insert this test right after the `refuses_a_no_op` test, separated by one blank line before and after:\n\n"
     "    #[tokio::test]\n"
     "    async fn refuses_a_no_op_in_a_batch() {\n"
     "        let (_d, ctx) = fixture();\n"
     "        write(&ctx, \"m.txt\", \"abc\");\n\n"
     "        let out = run(\n"
     "            &Edit,\n"
     "            &ctx,\n"
     "            json!({ \"path\": \"m.txt\", \"edits\": [{ \"old\": \"abc\", \"new\": \"abc\" }] }),\n"
     "        )\n"
     "        .await;\n\n"
     "        assert!(out.is_error);\n"
     "        assert!(out.text.contains(\"identical\"), \"{}\", out.text);\n"
     "    }\n",
     ("r", "        assert!(out.text.contains(\"identical\"), \"{}\", out.text);\n    }\n\n    #[tokio::test]\n    async fn reports_a_missing_file",
      "        assert!(out.text.contains(\"identical\"), \"{}\", out.text);\n    }\n\n"
      "    #[tokio::test]\n"
      "    async fn refuses_a_no_op_in_a_batch() {\n"
      "        let (_d, ctx) = fixture();\n"
      "        write(&ctx, \"m.txt\", \"abc\");\n\n"
      "        let out = run(\n"
      "            &Edit,\n"
      "            &ctx,\n"
      "            json!({ \"path\": \"m.txt\", \"edits\": [{ \"old\": \"abc\", \"new\": \"abc\" }] }),\n"
      "        )\n"
      "        .await;\n\n"
      "        assert!(out.is_error);\n"
      "        assert!(out.text.contains(\"identical\"), \"{}\", out.text);\n"
      "    }\n\n    #[tokio::test]\n    async fn reports_a_missing_file"))

case("rs-delete-test", "edit.rs", "delete",
     "Delete the test `accepts_edits_sent_as_a_json_string` entirely (its `#[tokio::test]` attribute, the function, "
     "and the blank line after it).",
     ("fn", _cut_between("    #[tokio::test]\n    async fn accepts_edits_sent_as_a_json_string",
                         "    #[tokio::test]\n    async fn refuses_both_shapes_at_once_and_changes_nothing")))

case("rs-unicode", "edit.rs", "unicode",
     "In the test `handles_absolute_paths_and_utf8`, append ` ✓` (a space and U+2713) to the file content it writes "
     "and to the content it expects at the end, i.e. `\"héllo 🦀 wörld ✓\"` and `\"héllo crab wörld ✓\"`.",
     ("r", '"héllo 🦀 wörld"', '"héllo 🦀 wörld ✓"'),
     ("r", '"héllo crab wörld"', '"héllo crab wörld ✓"'))

# ---------------------------------------------------------------- JavaScript (bruh bootstrap.js, 1627 lines)

case("js-hint", "bootstrap.js", "long-file",
     "In `unknownToolHint`, change the final fallback message so it says `lists tools whose names match` "
     "instead of `finds tools by name`.",
     ("r", "\"') finds tools by name\";", "\"') lists tools whose names match\";"))

case("js-condition", "bootstrap.js", "long-file",
     "In `lastDot`, treat `/` like `.` as a separator outside brackets: the `.` check becomes "
     "`(c === '.' || c === '/') && depth === 0`.",
     ("r", "      else if (c === '.' && depth === 0) return i;\n", "      else if ((c === '.' || c === '/') && depth === 0) return i;\n"))

# ---------------------------------------------------------------- TSX (bruh web UI)

case("tsx-map-insert", "diff-view.tsx", "insert",
     "Add two entries to `EXT_LANGUAGES` after `lua: \"lua\",`: `vue: \"vue\",` and then `dart: \"dart\",` (one per line, same indentation).",
     ("r", '  lua: "lua",\n', '  lua: "lua",\n  vue: "vue",\n  dart: "dart",\n'))

case("tsx-second-span", "diff-view.tsx", "near-duplicate",
     "In the `summary` row only (not the `hunk` row), render `{line.text.trim()}` instead of `{line.text}` in the "
     "`diff-code` span.",
     ("nth", '<span className="diff-code">{line.text}</span>', '<span className="diff-code">{line.text.trim()}</span>', 2, 2))

case("tsx-unicode-glyph", "diff-view.tsx", "unicode",
     "Change the hunk separator glyph `⋮` (U+22EE) to `⋯` (U+22EF).",
     ("r", "⋮", "⋯"))

case("tsx-rename-const", "diff-view.tsx", "rename",
     "Rename the constant `DIFF_PREVIEW_LINES` to `PREVIEW_LINE_LIMIT` everywhere.",
     ("all", "DIFF_PREVIEW_LINES", "PREVIEW_LINE_LIMIT", 3))

case("tsx-delete-jsx", "diff-view.tsx", "delete",
     "Remove the Copy button (the `<button>` with class `text-button diff-card-copy`) and the `{copyState && ...}` "
     "status line right after it. Change nothing else.",
     ("r", "        <button\n"
      "          type=\"button\"\n"
      "          className=\"text-button diff-card-copy\"\n"
      "          aria-label={`Copy changes to ${titlePath}`}\n"
      "          onClick={async () => {\n"
      "            setCopyState((await copyText(rawUnified)) ? \"Copied\" : \"Copy unavailable\");\n"
      "          }}\n"
      "        >\n"
      "          Copy\n"
      "        </button>\n"
      "        {copyState && <span className=\"diff-copy-status\" role=\"status\">{copyState}</span>}\n", ""))

# ---------------------------------------------------------------- YAML

case("yaml-second-timeout", "pages.yml", "near-duplicate",
     "Change `timeout-minutes` of the `deploy` job (not `build`) from 10 to 5.",
     ("nth", "    timeout-minutes: 10\n", "    timeout-minutes: 5\n", 2, 2))

case("yaml-list-insert", "pages.yml", "indentation",
     "Add `\"docs/specs/**\"` to the pull_request `paths` list, right after `\"docs/*.md\"`.",
     ("r", '      - "docs/*.md"\n', '      - "docs/*.md"\n      - "docs/specs/**"\n'))

case("yaml-insert-step", "pages.yml", "indentation",
     "In the `build` job, add a step right after the `astral-sh/setup-uv` step (after its `with:` block) with "
     "`name: Show uv version` and `run: uv --version`, formatted like the other steps.",
     ("r", "          enable-cache: false\n", "          enable-cache: false\n      - name: Show uv version\n        run: uv --version\n"))

case("yaml-third-token", "prometheus-kubernetes.yml", "near-duplicate",
     "In the `kubernetes-cadvisor` job only, change `credentials_file` to `/etc/prometheus/cadvisor-token`. "
     "The other jobs have the same line in identical blocks; leave them.",
     ("nth", "      credentials_file: /var/run/secrets/kubernetes.io/serviceaccount/token\n",
      "      credentials_file: /etc/prometheus/cadvisor-token\n", 3, 3))

case("yaml-second-module", "prometheus-kubernetes.yml", "near-duplicate",
     "In the `kubernetes-ingresses` job only, change `module: [http_2xx]` to `module: [http_2xx, tcp_connect]`.",
     ("nth", "      module: [http_2xx]\n", "      module: [http_2xx, tcp_connect]\n", 2, 2))

case("yaml-delete-job", "prometheus-kubernetes.yml", "delete",
     "Delete the whole `kubernetes-ingresses` scrape job: its preceding comment block, the job itself, and the blank "
     "line after it, so the comment of the pods job follows the services job directly after one blank line.",
     ("fn", _cut_between("  # Example scrape config for probing ingresses via the Blackbox Exporter.\n",
                         "  # Example scrape config for pods\n")))

# ---------------------------------------------------------------- justfile / Makefile

case("just-loop-insert", "justfile", "indentation",
     "In the `install-skills` recipe, add the line `chmod -R u+w \"$dst\"` inside the loop, right after "
     "`mv \"$dst.new\" \"$dst\"`, indented the same.",
     ("nth", '        mv "$dst.new" "$dst"\n', '        mv "$dst.new" "$dst"\n        chmod -R u+w "$dst"\n', 1, 1))

case("make-new-target", "segmentio.Makefile", "tabs",
     "Add a new target right after the `test-purego` target (one blank line before and after it):\n\n"
     "test-all: test bench-simple\n"
     "\t@echo \"all tests done\"\n\n"
     "(the recipe line starts with a tab), and add `test-all` at the end of the `.PHONY` line.",
     ("r", ".PHONY: test bench-simple clean update-golang-test fuzz fuzz-json\n",
      ".PHONY: test bench-simple clean update-golang-test fuzz fuzz-json test-all\n"),
     ("r", "test-purego:\n\tgo test -race -tags purego ./...\n",
      "test-purego:\n\tgo test -race -tags purego ./...\n\ntest-all: test bench-simple\n\t@echo \"all tests done\"\n"))

case("make-recipe", "segmentio.Makefile", "tabs",
     "In `bench-master`, check out `main` instead of `master` (only the `git checkout master` line changes).",
     ("r", "\tgit checkout master\n", "\tgit checkout main\n"))

# ---------------------------------------------------------------- Markdown

case("md-unicode-line", "context.md", "unicode",
     "Change the status markers line to: "
     "`Status markers: **implemented** — the code does this and there is a test; **planned** — specified, not yet built.`",
     ("r", "Status markers: **implemented** — the code does this and there is a test.\n",
      "Status markers: **implemented** — the code does this and there is a test; **planned** — specified, not yet built.\n"))

case("md-insert-section", "context.md", "insert",
     "Insert this section right before `## Lifetime` (followed by one blank line):\n\n"
     "## Limits\n\n"
     "**implemented.** A context file larger than 64 KiB is truncated with a note\n"
     "saying so; the rest of the prompt is unaffected.\n",
     ("r", "## Lifetime\n", "## Limits\n\n**implemented.** A context file larger than 64 KiB is truncated with a note\n"
      "saying so; the rest of the prompt is unaffected.\n\n## Lifetime\n"))

case("md-list-item", "context.md", "insert",
     "Add a fourth item `4. `GEMINI.md`` to the numbered list of context files, after `3. `CLAUDE.md``.",
     ("r", "3. `CLAUDE.md`\n", "3. `CLAUDE.md`\n4. `GEMINI.md`\n"))

# ---------------------------------------------------------------- Unicode-heavy YAML

case("de-ellipsis", "messages_de.yml", "unicode",
     "Change `common.loading` to `\"Lädt …\"` (keep the ellipsis character U+2026).",
     ("r", '    loading: "Wird geladen …"\n', '    loading: "Lädt …"\n'))

case("de-curly-quotes", "messages_de.yml", "unicode",
     "In `quotes.tip`, replace `⌘K` with `Strg+K`. Keep the German quotation marks „ and “ exactly as they are.",
     ("r", "Mit ⌘K öffnest", "Mit Strg+K öffnest"))

case("de-insert-key", "messages_de.yml", "unicode",
     "Under `units`, add `depth: \"Tiefe\"` right after `height`, with the same indentation.",
     ("r", '    height: "Höhe"\n', '    height: "Höhe"\n    depth: "Tiefe"\n'))

case("de-endash", "messages_de.yml", "unicode",
     "Change `errors.not_found` to `\"Diese Seite gibt es nicht – bitte prüfe die Adresse.\"` (with the en dash U+2013).",
     ("r", '"Seite nicht gefunden – bitte prüfe die Adresse."', '"Diese Seite gibt es nicht – bitte prüfe die Adresse."'))


def expected(c, text):
    for op in c["ops"]:
        kind = op[0]
        if kind == "r":
            _, old, new = op
            n = text.count(old)
            assert n == 1, f"{c['id']}: {old!r} occurs {n} times"
            text = text.replace(old, new)
        elif kind == "all":
            _, old, new, want = op
            n = text.count(old)
            assert n == want, f"{c['id']}: {old!r} occurs {n} times, not {want}"
            text = text.replace(old, new)
        elif kind == "nth":
            _, old, new, k, want = op
            n = text.count(old)
            assert n == want, f"{c['id']}: {old!r} occurs {n} times, not {want}"
            pos = -1
            for _ in range(k):
                pos = text.index(old, pos + 1)
            text = text[:pos] + new + text[pos + len(old) :]
        elif kind == "fn":
            text = op[1](text)
        else:
            raise ValueError(kind)
    return text


def load():
    """Cases with `path`, `original` and `expected` filled in."""
    out = []
    for c in C:
        original = (FIXTURES / c["file"]).read_bytes().decode("utf-8")
        exp = expected(c, original)
        assert exp != original, c["id"]
        out.append({**c, "path": PATHS[c["file"]], "original": original, "expected": exp})
    return out


CASES = C
