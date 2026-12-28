"""Scripts models wrote in real sessions (sanitized), and what a good runtime does with them.

expect:
  works: fragments the script's result must contain (and it must not fail)
  absent: fragments it must not contain
  files: {path: fragments} the working copy must contain afterwards
  hint: fragments the failure must contain: the error teaches the fix
Fragments starting with "re:" are regular expressions. In sources, § stands
for a backtick and $@{ for a template interpolation, so the cases stay readable.
"""

GO = "package a\n\nfunc New(x int) {}\nfunc Newer() {}\n"
CODES = "code\ncodex\nencode it\n"
DOTS = "a.b\naxb\n"

CASES = [
    # ---- escapes: a shell command inside a JS template literal ----------------------
    {"id": "tagged-paren", "category": "escape", "files": {"a.go": GO},
     "source": r"""return (await bash§rg -n 'func New\(' a.go§).stdout;""",
     "expect": {"works": ["func New(x int)"]}},
    {"id": "tagged-word-boundary", "category": "escape", "files": {"f.txt": CODES},
     "source": r"""return (await bash§rg -c '\bcode\b' f.txt§).stdout;""",
     "expect": {"works": ["re:^1\\s*$"]}},
    {"id": "tagged-digit", "category": "escape", "files": {"f.txt": "v12 x vv\n"},
     "source": r"""return (await bash§rg -o 'v\d+' f.txt§).stdout;""",
     "expect": {"works": ["v12"]}},
    {"id": "tagged-interp-escape", "category": "escape", "files": {"a.go": GO},
     "source": r"""const p = 'a.go'; return (await bash§rg -n 'New\(' $@{p}§).stdout;""",
     "expect": {"works": ["func New(x int)"]}},
    {"id": "call-paren", "category": "escape", "files": {"a.go": GO},
     "source": r"""const r = await bash(§cd . && rg -n 'func New\(' a.go§);
return r.stdout;""",
     "expect": {"works": ["func New(x int)"]}},
    {"id": "call-dot-silent", "category": "escape", "files": {"f.txt": DOTS},
     "source": r"""return (await bash(§rg -c 'a\.b' f.txt§)).stdout;""",
     "expect": {"works": ["re:^1\\s*$"]}},
    {"id": "call-python-digit", "category": "escape",
     "source": r"""return (await bash(§python3 -c "import re; print(re.findall(r'\d+', 'a12b3'))"§)).stdout;""",
     "expect": {"works": ["['12', '3']"]}},
    {"id": "call-word-boundary", "category": "escape", "files": {"f.txt": CODES},
     "source": r"""return (await bash(§rg -n "\bcode\b" f.txt§)).stdout;""",
     "expect": {"works": ["1:code"], "absent": ["codex"]}},
    {"id": "string-paren", "category": "escape", "files": {"a.go": GO},
     "source": r"""return (await bash("rg -n 'func New\(' a.go")).stdout;""",
     "expect": {"works": ["func New(x int)"]}},
    # Correct escaping keeps working.
    {"id": "call-double-escaped", "category": "escape-ok", "files": {"a.go": GO},
     "source": r"""return (await bash(§rg -n 'func New\\(' a.go§)).stdout;""",
     "expect": {"works": ["func New(x int)"]}},
    {"id": "tagged-double-escaped", "category": "escape-ok", "files": {"f.txt": DOTS},
     "source": r"""return (await bash§rg -c "a\\.b" f.txt§).stdout;""",
     "expect": {"works": ["re:^1\\s*$"]}},
    {"id": "tagged-newline", "category": "escape-ok",
     "source": r"""return (await bash§printf 'a\nb'§).stdout;""",
     "expect": {"works": ["a\nb"]}},
    {"id": "tagged-dollar", "category": "escape-ok",
     "source": r"""return (await bash§echo \$@{HOME:+set}§).stdout;""",
     "expect": {"works": ["set"]}},
    {"id": "call-backtick-escape", "category": "escape-ok",
     "source": r"""return (await bash(§echo "\§date -d @0 -u +%Y\§"§)).stdout;""",
     "expect": {"works": ["1970"]}},
    {"id": "js-regex-untouched", "category": "escape-ok",
     "source": r"""const s = 'a(b'; return s.replace(new RegExp('\\('), '[') + ' ' + /\d+/.exec('x42')[0];""",
     "expect": {"works": ["a[b 42"]}},

    # ---- exit codes ----------------------------------------------------------------------
    {"id": "rg-no-match", "category": "exit", "files": {"f.txt": CODES},
     "source": r"""const [hits, all] = await Promise.all([bash§rg -n 'zzz_nomatch' f.txt§, bash§cat f.txt§]);
return JSON.stringify({hits: hits.exitCode, all: all.stdout});""",
     "expect": {"works": ['re:"hits":\\s*1', "codex"]}},
    {"id": "grep-no-match", "category": "exit", "files": {"f.txt": CODES},
     "source": r"""const r = await bash(§cd . && grep -n zzz f.txt§); return JSON.stringify(r);""",
     "expect": {"works": ['re:"exitCode":\\s*1', '"stdout":""']}},

    # ---- arguments: what models pass -----------------------------------------------------
    {"id": "undefined-cursor", "category": "args",
     "source": r"""const all = []; let cursor;
do { const r = await sessions.search({limit: 50, cursor}); all.push(...r.sessions); cursor = r.next_cursor ?? undefined; } while (cursor);
return {n: all.length};""",
     "expect": {"works": ['"n"']}},
    {"id": "undefined-write-option", "category": "args",
     "source": r"""await write({path: 'x.txt', content: 'hi', computer: undefined}); return await read.text('x.txt');""",
     "expect": {"works": ["hi"]}},
    {"id": "sessions-search-query", "category": "args",
     "source": r"""const s = await sessions.search({query: 'tasks panel'}); return s;""",
     "expect": {"works": ['"sessions"']}},
    {"id": "models-search-string", "category": "args",
     "source": r"""const m = await models.search('mock'); return m;""",
     "expect": {"works": ['"models"']}},
    {"id": "limit-over-max", "category": "args",
     "source": r"""const r = await sessions.search({limit: 400}); return r;""",
     "expect": {"works": ['"sessions"']}},
    {"id": "provider-string", "category": "args",
     "source": r"""const m = await models.search({provider: 'mock/default'}); return m;""",
     "expect": {"works": ['"models"']}},
    {"id": "describe-then", "category": "args",
     "source": r"""return tools.describe('bash').then(d => d.name).catch(e => 'ERR ' + e);""",
     "expect": {"works": ["bash"], "absent": ["ERR"]}},
    {"id": "stdout-json", "category": "args",
     "source": r"""const r = await bash(§echo '{"a":1}'§); return JSON.parse(r.stdout).a + 41;""",
     "expect": {"works": ["re:^42\\s*$"]}},

    # ---- names: guessed members ------------------------------------------------------------
    {"id": "sessions-list", "category": "names",
     "source": r"""return await sessions.list({});""",
     "expect": {"hint": ["sessions.search"]}},
    {"id": "bash-raw", "category": "names",
     "source": r"""return await bash.raw('echo hi');""",
     "expect": {"hint": ["bash.bg", "{exitCode, stdout, stderr}"]}},
    {"id": "mcp-missing-server", "category": "names",
     "source": r"""return await mcp.weather.tools.list_zones({});""",
     "expect": {"hint": ["weather", "re:no MCP server"]}},
    {"id": "client-tool-name", "category": "names",
     "source": r"""return await tools.call('mcp__bruh__bash', {command: 'echo via-prefix'});""",
     "expect": {"works": ["via-prefix"]}},
    {"id": "claude-code-name", "category": "names", "files": {"a.txt": "one\n"},
     "source": r"""return await tools.call('Edit', {file_path: 'a.txt', old_string: 'one', new_string: 'two'});""",
     "expect": {"hint": ["'edit'"]}},
    {"id": "namespace-as-tool", "category": "names",
     "source": r"""return await tools.call('sessions', {query: 'x'});""",
     "expect": {"hint": ["sessions.search"]}},
    {"id": "self-global", "category": "names",
     "source": r"""return await self.inspect({});""",
     "expect": {"hint": ["import { self } from 'bruh'"]}},
    {"id": "self-imported", "category": "names",
     "source": r"""import { self } from 'bruh'; return await self.inspect({});""",
     "expect": {"works": ["generation"]}},

    # ---- limits: values that go to code, not to the model -----------------------------------
    {"id": "bash-large-output", "category": "limits",
     "source": r"""const t = (await bash§seq 1 30000§).stdout; const lines = t.trim().split('\n'); return {n: lines.length, last: lines.at(-1)};""",
     "expect": {"works": ['re:"n":\\s*30000', 're:"last":\\s*"30000"']}},
    {"id": "bash-large-json", "category": "limits",
     "source": r"""const a = JSON.parse((await bash§python3 -c 'import json; print(json.dumps(list(range(40000))))'§).stdout); return a.length;""",
     "expect": {"works": ["40000"]}},
    {"id": "read-text-large", "category": "limits",
     "source": r"""import { writeFileSync } from 'node:fs'; writeFileSync('big.txt', 'x'.repeat(400000)); const t = await read.text('big.txt'); return t.length;""",
     "expect": {"works": ["400000"]}},
    {"id": "wall-kill-names-call", "category": "limits",
     "config": {"script": {"execution": {"background": {"wall_time_ms": 4000}}}},
     "source": r"""console.log('step one done'); await bash('sleep 20', {timeoutMs: 3600000}); return 'never';""",
     "expect": {"hint": ["step one done", "re:wall", "background"]}},

    # ---- syntax: content embedded in literals ------------------------------------------------
    {"id": "backtick-in-template", "category": "syntax",
     "source": r"""await write('notes.md', §Use the §foo§ helper.
§);
return 'ok';""",
     "expect": {"hint": ["backtick"]}},
    {"id": "nul-in-write", "category": "syntax",
     "source": "await write('z.go', §var z = '\\0'\n§); return 'ok';",
     "expect": {"hint": ["re:NUL|null byte", "\\0"]}},

    # ---- runtime: Node modules ----------------------------------------------------------------
    {"id": "crypto-sha256", "category": "runtime",
     "source": r"""import { createHash } from 'node:crypto'; return createHash('sha256').update('abc').digest('hex');""",
     # node:crypto and node:zlib are not in the runtime (3 failures in 40,704 calls
     # since the description says so); the error names the way around.
     "expect": {"hint": ["sha256sum"]}},
    {"id": "crypto-random", "category": "runtime",
     "source": r"""import { randomUUID, randomBytes } from 'node:crypto'; return [randomUUID(), randomBytes(4).toString('hex')];""",
     "expect": {"hint": ["/dev/urandom"]}},
    {"id": "zlib-gunzip", "category": "runtime",
     "source": r"""import { gzipSync, gunzipSync } from 'node:zlib'; return gunzipSync(gzipSync(Buffer.from('round trip'))).toString();""",
     "expect": {"hint": ["gunzip"]}},
]

for case in CASES:
    case["source"] = case["source"].replace("§", "\x60").replace("$@{", "$" "{")
