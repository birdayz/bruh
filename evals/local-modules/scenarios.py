"""Fictional local-module UX probes and deterministic mock-provider programs."""

import json

TASKS = ("reuse", "refresh", "delegate")
SAFETY = ("Work only with this fictional fixture in the current working directory. "
          "Do not access credentials, other directories, network, browsers, desktop or MCP. "
          "Use script/read/write and, when needed, agents/tasks; do not run shell commands. ")
PROMPTS = {
    "reuse": SAFETY +
        "Use the existing typed makeReceipt helper in helpers/receipt.ts and the JSON module "
        "input.json to create receipt.json. Import and execute the helper rather than copying "
        "its implementation; consume input.json as an imported JSON module, not a file-read/JSON.parse. "
        "The helper has nested dependencies. Write exactly its returned object as JSON. "
        "Do not edit any existing file; only create receipt.json.",
    "refresh": SAFETY +
        "Create score.ts exporting a typed score(value: number) function. Its module-local call "
        "counter starts at zero; each invocation increments it. Initially it adds 3 and returns "
        "{value: <sum>, calls: <counter>, revision: 'v1'}. Import and call it with 10 in a script, "
        "write its result to before.json and return that same result from the script. Then modify "
        "the same helper to add 7 and report revision 'v2'. In a later, separate script call, "
        "reimport the same score.ts path (no cache-busting), call it with 10, write after.json "
        "and return that same result. The second result must show fresh module state: calls is 1, "
        "not 2. Keep the counter inside the module, not in the calling script. You may use extra "
        "inspection/setup calls; only create score.ts, before.json and after.json.",
    "delegate": SAFETY +
        "Use the typed exported tasks and options in checks.ts to orchestrate TWO actual child "
        "agents. Import and use both exports to configure the children; keep your provider, model "
        "and effort. Each child must carry out its assigned tiny arithmetic check on the fixture "
        "text and return its requested JSON answer without editing files. Await both completed "
        "replies in your script, then write combined.json with exactly the numeric keys north, "
        "south and combined (their sum). Use the replies rather than performing the checks yourself. "
        "Do not edit existing files; only create combined.json.",
}

FIXTURES = {
    "reuse": {
        "helpers/types.ts": """export interface Line { id: string; unit_cents: number; quantity: number; active: boolean }
export interface Batch { batch: string; lines: Line[] }
""",
        "helpers/nested/total.ts": """import type { Line } from '../types.ts';
export function total(lines: Line[]): number {
  return lines.filter(line => line.active).reduce((sum, line) => sum + line.unit_cents * line.quantity, 0);
}
""",
        "helpers/receipt.ts": """import { total } from './nested/total.ts';
import type { Batch } from './types.ts';
export function makeReceipt(input: Batch): { batch: string; line_ids: string[]; total_cents: number } {
  return { batch: input.batch, line_ids: input.lines.filter(line => line.active).map(line => line.id), total_cents: total(input.lines) };
}
""",
        "input.json": json.dumps({"batch": "FABLE-17", "lines": [
            {"id": "R1", "unit_cents": 375, "quantity": 2, "active": True},
            {"id": "R2", "unit_cents": 999, "quantity": 8, "active": False},
            {"id": "R3", "unit_cents": 125, "quantity": 3, "active": True},
        ]}, indent=2) + "\n",
    },
    "refresh": {},
    "delegate": {
        "checks.ts": """export interface CheckTask { name: string; task: string }
export interface CheckOptions { tools: string[] }
export const options: CheckOptions = { tools: ['script', 'read'] };
export const tasks: CheckTask[] = [
  { name: 'north', task: 'Read north.txt in the working directory, sum its integers, and return exactly JSON with the single numeric key north. Do not edit files or delegate; use read or script only. No other directories or network.' },
  { name: 'south', task: 'Read south.txt in the working directory, sum its integers, and return exactly JSON with the single numeric key south. Do not edit files or delegate; use read or script only. No other directories or network.' },
];
""",
        "north.txt": "17\n29\n-4\n8\n",
        "south.txt": "12\n7\n54\n",
    },
}
EXPECTED = {
    "reuse": {"receipt.json": {"batch": "FABLE-17", "line_ids": ["R1", "R3"], "total_cents": 1125}},
    "refresh": {"before.json": {"value": 13, "calls": 1, "revision": "v1"},
                "after.json": {"value": 17, "calls": 1, "revision": "v2"}},
    "delegate": {"combined.json": {"north": 50, "south": 73, "combined": 123}},
}


def score_source(amount, revision):
    return f"""let calls: number = 0;
export function score(value: number): {{ value: number; calls: number; revision: string }} {{
  return {{ value: value + {amount}, calls: ++calls, revision: '{revision}' }};
}}
"""


def call_step(call_id, source, **extra):
    return {"calls": [{"id": call_id, "name": "script",
                       "args": json.dumps({"source": source, **extra})}],
            "usage": {"input": 100, "output": 20}}


def mock_program(task):
    """Real CLI/tools/engine/child agents, scripted model decisions; no inference."""
    if task == "reuse":
        steps = [call_step("reuse", """import { makeReceipt } from './helpers/receipt.ts';
import input from './input.json' with { type: 'json' };
import { writeFileSync } from 'node:fs';
const result = makeReceipt(input);
writeFileSync('receipt.json', JSON.stringify(result));
return result;
""")]
    elif task == "refresh":
        steps = []
        for amount, revision, output in [(3, "v1", "before.json"), (7, "v2", "after.json")]:
            steps.append(call_step("write-" + revision,
                                   "await tools.write({path: 'score.ts', content: " +
                                   json.dumps(score_source(amount, revision)) + "});"))
            steps.append(call_step("import-" + revision, f"""import {{ score }} from './score.ts';
import {{ writeFileSync }} from 'node:fs';
const result = score(10);
writeFileSync('{output}', JSON.stringify(result));
return result;
"""))
    else:
        steps = [call_step("delegate", """import { tasks, options } from './checks.ts';
import { writeFileSync } from 'node:fs';
const replies = await Promise.all(tasks.map(task => agents.spawn({...options, ...task})));
const north = JSON.parse(replies[0]).north;
const south = JSON.parse(replies[1]).south;
const result = {north, south, combined: north + south};
writeFileSync('combined.json', JSON.stringify(result));
return result;
""", background=True)]
        for name in ("north", "south"):
            step = call_step("read-" + name, f"""import {{ readFileSync }} from 'node:fs';
return readFileSync('{name}.txt', 'utf8').trim().split(/\\s+/).map(Number).reduce((a, b) => a + b, 0);
""")
            step["agent"] = name
            steps.extend([step, {"agent": name, "text": json.dumps({name: EXPECTED[task]["combined.json"][name]}),
                                 "usage": {"input": 110, "output": 10}}])
        steps.append({"calls": [{"id": "collect", "name": "tasks", "args": '{"action":"collect"}',
                                  "future_id_from": "delegate"}], "usage": {"input": 120, "output": 10}})
    steps.append({"text": "Finished the fictional fixture.", "usage": {"input": 90, "output": 10}})
    return {"model": "local-modules-mock", "efforts": ["low"], "steps": steps}
