"""Held out: failing scripts from the survey, lightly adapted, written
after the fixes and not used to design them. Same format as cases.py; § is a
backtick, $@{ a template interpolation. "steps" run as consecutive scripts."""

GO = "package q\n\nfunc init() {}\nfunc resolveFieldName(x int) {}\n"
TR = "struct t { md: 1, forSchema: 2 }\nx.md = 3\nqueryTranslator{\n"
SEARCH = "const s = await sessions.search({limit: 5}); return s.sessions.map(x => x.id);"
# The model carries an id it saw into its next script; here, through a file.
SAVE_IDS = "import { writeFileSync } from 'node:fs'; const s = await sessions.search({limit: 5}); writeFileSync('ids.json', JSON.stringify(s.sessions.map(x => x.id))); return s;"
READ_SAVED = "import { readFileSync } from 'node:fs'; const [id] = JSON.parse(readFileSync('ids.json', 'utf8')); return await sessions.read({id, limit: 100});"

HELDOUT = [
    {"id": "ho-models-list", "category": "heldout",
     "source": r"""return await models.list();""",
     "expect": {"works": ['"models"']}},
    {"id": "ho-models-list-keys", "category": "heldout",
     "source": r"""const m = await models.list(); return {type: typeof m, keys: Object.keys(m), isArray: Array.isArray(m)};""",
     "expect": {"works": ['"keys"']}},
    {"id": "ho-export-default-search", "category": "heldout",
     "source": r"""const ops = await tools.search('sessions search'); export default ops;""",
     "expect": {"works": ["sessions.search"]}},
    {"id": "ho-models-search-name", "category": "heldout",
     "source": r"""return await models.search('gpt-6.1-sol');""",
     "expect": {"works": ['"models"']}},
    {"id": "ho-models-list-limit", "category": "heldout",
     "source": r"""return await tools.call('models.list', {provider: 'mock', limit: 200});""",
     "expect": {"works": ['"models"']}},
    {"id": "ho-describe-catch", "category": "heldout",
     "source": r"""const d = await tools.describe('sessions').catch(e => String(e));
return JSON.stringify(d).slice(0, 2500);""",
     "expect": {"works": ["sessions.search"]}},
    {"id": "ho-sessions-query-limit", "category": "heldout",
     "source": r"""const res = await sessions.search({query: "deploy", limit: 20});
const res3 = await sessions.search({limit: 20});
return {hits: res, recent: res3};""",
     "expect": {"works": ['"hits"', '"recent"']}},
    {"id": "ho-read-id-next-script", "category": "heldout",
     "steps": [SEARCH, r"""const ids = (await sessions.search({limit: 5})).sessions.map(x => x.id);
const r = await sessions.read({id: ids[0], offset: 0, limit: 400});
return r.items.slice(-6).map(i => [i.kind, i.text.slice(0, 200)]);"""],
     "expect": {"works": ["tool_call"]}},
    {"id": "ho-read-handle-from-earlier", "category": "heldout",
     "steps": [SAVE_IDS, READ_SAVED],
     "expect": {"works": ['"items"']}},
    {"id": "ho-tagged-init-paren", "category": "heldout", "files": {"q.go": GO},
     "source": r"""const inits = (await bash§rg -n 'func init\(' .§).stdout;
return { inits };""",
     "expect": {"works": ["func init()"]}},
    {"id": "ho-tagged-alternation", "category": "heldout", "files": {"q.go": GO},
     "source": r"""const rgOut = (await bash§rg -n "validateSortOrder|resolveFieldName\(" .§).stdout;
return rgOut;""",
     "expect": {"works": ["resolveFieldName(x int)"]}},
    {"id": "ho-tagged-boundary-class", "category": "heldout", "files": {"t.go": TR},
     "source": r"""const r = await bash§rg -n '\b(md|forSchema)\s*:' t.go; rg -n '\.(md|forSchema)\s*=' t.go; rg -n 'queryTranslator\{' t.go§; return r.stdout;""",
     "expect": {"works": ["1:struct", "2:x.md", "3:cascades"]}},
    {"id": "ho-sed-backref-tagged", "category": "heldout", "files": {"l.rs": "    ui.inbox.push_user(x));\n"},
     "source": r"""await bash§sed -i -E 's/(ui\.inbox\.push_user\((.*)\));$/\1.unwrap();/' l.rs§;
const r = await bash(§grep -n "push_user" l.rs§);
return r.stdout;""",
     "expect": {"works": ["push_user(x)).unwrap();"]}},
    {"id": "ho-sed-backref-call", "category": "heldout", "files": {"l.rs": "a1\n"},
     "source": r"""return (await bash(§sed -E 's/a([0-9])/b\1/' l.rs§)).stdout;""",
     "expect": {"hint": ["\\\\1"]}},
    {"id": "ho-tools-read-object", "category": "heldout", "files": {"m.json": '{"content": [{"type": "text"}]}'},
     "source": r"""const raw = await tools.read({path: 'm.json'}); return {type: typeof raw, keys: Object.keys(raw)};""",
     "expect": {"works": ['"keys"']}},
    {"id": "ho-skills-call-action", "category": "heldout",
     "source": r"""return {models: await models.list(), webTools: await tools.search('web search')};""",
     "expect": {"works": ['"models"', '"webTools"']}},
    {"id": "ho-grep-alternation-call", "category": "heldout", "files": {"n.go": "pickStates()\nOnEvent\nother\n"},
     "source": r"""return (await bash(§grep -n "pickStates\|OnEvent" n.go§)).stdout;""",
     "expect": {"works": ["1:pickStates", "2:OnEvent"]}},
    {"id": "ho-shell-var-in-template", "category": "heldout",
     "source": r"""const r = await bash(§u=http://x/y#z; echo "$@{u%%#*}"§, {timeoutMs: 1000});
return r.stdout;""",
     "expect": {"hint": ["\\$" "{"]}},
]

for case in HELDOUT:
    for key in ("source",):
        if key in case:
            case[key] = case[key].replace("§", "\x60").replace("$@{", "$" "{")
    if "steps" in case:
        case["steps"] = [s.replace("§", "\x60").replace("$@{", "$" "{") for s in case["steps"]]
