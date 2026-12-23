// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create } from "@bufbuild/protobuf";
import { EntrySchema } from "@/gen/bruh/web/v1/web_pb";
import { CommitSchema } from "@/gen/bruh/web/v1/effects_pb";
import { blocksOf, packEffect, parsePresentation } from "@/lib/chat";
import { TranscriptBlock } from "./transcript";

let root: Root;
let el: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  el = document.createElement("div");
  document.body.append(el);
  root = createRoot(el);
});
afterEach(async () => {
  await act(async () => root.unmount());
  el.remove();
  vi.unstubAllGlobals();
});

const act_ = (name: string, args: object, result: string, is_error = false) => ({ name, arguments: JSON.stringify(args), result, is_error });
const calls = [
  act_("read", { path: "src/a.ts" }, "a"),
  act_("bash", { command: "rg -n foo src" }, "src/a.ts:1:foo"),
  act_("bash", { command: "npm run typecheck" }, "src/a.ts\nsrc/a.ts(1,1): error TS2304: Cannot find name 'x'.\n(exit 2)", true),
  act_("bash", { command: "git commit -am fix" }, "[main abc1234] Fix it"),
  act_("zigbee.list_devices", {}, "[]"),
  act_("zigbee.list_devices", {}, "[]"),
];
const activity = [
  { kind: "explore", calls: [0, 1], failed: 0, explore: [{ kind: "read", path: "src/a.ts", call: 0 }, { kind: "search", pattern: "foo", paths: ["src"], call: 1 }] },
  { kind: "command", calls: [2], failed: 1, commands: [{ command: "npm run typecheck", exit: 2, call: 2 }] },
  { kind: "commit", calls: [3], failed: 0 },
  { kind: "tool", name: "zigbee.list_devices", calls: [4, 5], failed: 0 },
];
const presentation = (extra: object = {}) => JSON.stringify({ kind: "code_execution", language: "typescript", source: "", logs: [], calls, activity, omitted: { calls: 3, failed: 0 }, ...extra });
const commit = packEffect(create(CommitSchema, { hash: "abc1234def", branch: "main", subject: "Fix it", author: "A", email: "a@x", date: new Date().toISOString(), files: [], added: 1, removed: 0 }));

const render = (json = presentation()) => {
  const { blocks } = blocksOf([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "s", name: "script", args: JSON.stringify({ source: "" }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "s", elapsedMs: 10n, presentationJson: json, effects: [commit] } } }),
  ], 0);
  return act(async () => root.render(<>{blocks.map((block) => (
    <TranscriptBlock key={block.key} block={block} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => "red"} />
  ))}</>));
};
const rows = () => [...el.querySelectorAll(".activity-row")].map((row) => [
  row.querySelector(".activity-verb")!.textContent, row.querySelector(".activity-summary")!.textContent,
]);

it("summarizes a script by kind, in the order each kind first appeared", async () => {
  await render();
  expect(rows()).toEqual([
    ["Explored", "1 file, 1 search"],
    ["Ran", "npm run typecheck · exit 2"],
    ["Committed", "abc1234 Fix it"],
    ["Called", "zigbee.list_devices ×2"],
  ]);
  expect(el.querySelector(".activity-more")!.textContent).toBe("3 more calls · counted, not recorded");
  // Without per-call tabs: the rows stand for them.
  expect(el.querySelectorAll(".script-tab")).toHaveLength(1);
});

it("keeps a failure in view, with the line that says what failed", async () => {
  await render();
  const failed = el.querySelector(".activity-row.is-failed")!;
  expect(failed.querySelector(".activity-verb")!.textContent).toBe("Ran");
  expect(failed.querySelector(".activity-message")!.textContent).toBe("src/a.ts(1,1): error TS2304: Cannot find name 'x'.");
});

it("opens an effect's card inside its row instead of below the card", async () => {
  await render();
  const commitRow = el.querySelector('.activity-row[data-kind="commit"]')!;
  expect(commitRow.querySelector(".tool-commits")).not.toBeNull();
  expect(el.querySelectorAll(".tool-commits")).toHaveLength(1);
});

it("lists an exploration's actions, the verb once for a run", async () => {
  await render();
  const verbs = [...el.querySelectorAll('.activity-row[data-kind="explore"] .activity-explore-verb')].map((v) => v.textContent);
  expect(verbs).toEqual(["Read", "Search"]);
});

it("keeps the cards below a script without activity", async () => {
  await render(presentation({ activity: undefined }));
  expect(el.querySelector(".activity-list")).toBeNull();
  expect(el.querySelectorAll(".tool-commits")).toHaveLength(1);
});

it("lists an edit's files while closed, and the rest on request", async () => {
  const files = Array.from({ length: 6 }, (_, i) => ({ path: `src/f${i}.ts`, added: 1, removed: 0, lines: [] }));
  await render(presentation({ files, activity: [{ kind: "edit", calls: [0], failed: 0 }] }));
  const names = () => [...el.querySelectorAll(".activity-file-path")].map((p) => p.textContent);
  expect(names()).toEqual(["src/f0.ts", "src/f1.ts", "src/f2.ts", "src/f3.ts"]);
  await act(async () => el.querySelector<HTMLButtonElement>(".activity-files-more button")!.click());
  expect(names()).toHaveLength(6);
  expect(el.querySelector(".activity-files-more")).toBeNull();
});

it("opens every row to the calls behind it, whatever it summarizes first", async () => {
  await render();
  for (const row of el.querySelectorAll(".activity-row")) {
    const names = [...row.querySelectorAll(".script-call-name")].map((n) => n.textContent);
    expect(names.length, row.getAttribute("data-kind")!).toBeGreaterThan(0);
  }
  const explore = el.querySelector('.activity-row[data-kind="explore"]')!;
  expect([...explore.querySelectorAll(".script-call-name")].map((n) => n.textContent)).toEqual(["read", "bash"]);
  expect(explore.querySelector(".activity-calls > summary")!.textContent).toBe("2 calls");
});

it("rejects a malformed activity rather than half-drawing it", () => {
  expect(parsePresentation(presentation({ activity: [{ kind: "explore", calls: "0" }] }))).toBeUndefined();
  expect(parsePresentation(presentation())?.activity).toHaveLength(4);
});
