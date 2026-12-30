// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { Code, ConnectError, createClient, createRouterTransport, type ServiceImpl } from "@connectrpc/connect";
import { BruhService, EntrySchema, type ListExecutionCallsRequest } from "@/gen/bruh/web/v1/web_pb";
import { ActivityGroup_Kind as Kind, CommitSchema, MessageSentSchema, MessageSent_Kind as SentKind, PushSchema, ScriptActivitySchema, TestReportSchema, TestReport_Runner as Runner, type ActivityGroupSchema } from "@/gen/bruh/web/v1/effects_pb";
import { blocksOf, packEffect } from "@/lib/chat";
import { ExecutionScopeContext } from "@/lib/execution-calls";
import { client } from "@/lib/rpc";
import { TranscriptBlock } from "./transcript";

let root: Root;
let el: HTMLDivElement;
const original = { ...client };
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  el = document.createElement("div");
  document.body.append(el);
  root = createRoot(el);
});
afterEach(async () => {
  await act(async () => root.unmount());
  el.remove();
  Object.assign(client, original);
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
type Group = MessageInitShape<typeof ActivityGroupSchema>;
const groups: Group[] = [
  { kind: Kind.EXPLORE, calls: 2, itemized: [0, 1], explore: [
    { action: { case: "read", value: { path: "src/a.ts" } }, call: 0 },
    { action: { case: "search", value: { pattern: "foo", paths: ["src"] } }, call: 1 },
  ] },
  { kind: Kind.COMMAND, calls: 1, failed: 1, itemized: [2], commands: [{ command: "npm run typecheck", exit: 2, call: 2 }] },
  { kind: Kind.COMMIT, calls: 1, itemized: [3] },
  { kind: Kind.TOOL, name: "zigbee.list_devices", calls: 2, itemized: [4, 5] },
];
const presentation = (extra: object = {}) => JSON.stringify({ kind: "code_execution", language: "typescript", source: "", logs: [], calls, omitted: { calls: 3, failed: 0 }, ...extra });
const commit = packEffect(create(CommitSchema, { hash: "abc1234def", branch: "main", subject: "Fix it", author: "A", email: "a@x", date: new Date().toISOString(), files: [], added: 1, removed: 0 }));
const activity = (of: Group[] = groups) => packEffect(create(ScriptActivitySchema, { groups: of }));

const render = (json = presentation(), effects = [commit, activity()]) => {
  const { blocks } = blocksOf([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "s", name: "script", args: JSON.stringify({ source: "" }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "s", elapsedMs: 10n, presentationJson: json, effects } } }),
  ], 0);
  return act(async () => root.render(<ExecutionScopeContext.Provider value={{ conversationId: "c1", agent: "root" }}>{blocks.map((block) => (
    <TranscriptBlock key={block.key} block={block} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => "red"} />
  ))}</ExecutionScopeContext.Provider>));
};
const rows = () => [...el.querySelectorAll(".activity-row")].map((row) => [
  row.querySelector(".activity-verb")!.textContent, row.querySelector(".activity-summary")!.textContent,
]);
/** A host whose call log is `log`, recording what it was asked. */
const callLog = (log: typeof calls, impl: Partial<ServiceImpl<typeof BruhService>> = {}) => {
  const asked: ListExecutionCallsRequest[] = [];
  Object.assign(client, createClient(BruhService, createRouterTransport(({ service }) => void service(BruhService, {
    listExecutionCalls: (request) => {
      asked.push(request);
      const picked = log.map((call, ordinal) => ({ ...call, ordinal })).filter((call) => request.name === undefined || call.name === request.name);
      return { total: picked.length, calls: picked.slice(request.offset, request.offset + request.limit).map(({ is_error, ...call }) => ({ ...call, isError: is_error })) };
    },
    ...impl,
  }))));
  return asked;
};
const row = (kind: string) => el.querySelector<HTMLElement>(`.activity-row[data-kind="${kind}"]`)!;
/** Opens a row as a click on its summary would: a closed row builds nothing inside it. */
const openRow = (kind: string) => toggle(row(kind).querySelector<HTMLDetailsElement>(":scope > details")!, true);
const summaryOf = (kind: string) => row(kind).querySelector(".activity-summary")!.textContent;
/** Opens or closes a disclosure as a click on its summary would. */
const toggle = (details: HTMLDetailsElement, open: boolean) => act(async () => {
  details.open = open;
  details.dispatchEvent(new Event("toggle"));
});
const push = (branch: string, from?: string) => packEffect(create(PushSchema, { remote: "origin", branch, from, to: "9b2e41f07c", commits: ["9b2e41f07c"] }));
const sent = (to: string) => packEffect(create(MessageSentSchema, { to: { case: "agent", value: to }, kind: SentKind.NOTE, body: `Hello ${to}.` }));
const names = (scope: Element) => [...scope.querySelectorAll(".script-call-name")].map((n) => n.textContent);

it("summarizes a script by kind, in the order each kind first appeared", async () => {
  await render();
  expect(rows()).toEqual([
    ["Explored", "1 file, 1 search"],
    ["Ran", "npm run typecheck · exit 2"],
    // Its card is in view and says the rest.
    ["Committed", ""],
    ["Called", "zigbee.list_devices ×2"],
  ]);
  expect(el.querySelector(".activity-more summary")!.textContent).toBe("All 9 calls, in order");
  // Without per-call tabs: the rows stand for them.
  expect(el.querySelectorAll(".script-tab")).toHaveLength(1);
});

it("keeps a failure in view, with the line that says what failed", async () => {
  await render();
  const failed = el.querySelector(".activity-row.is-failed")!;
  expect(failed.querySelector(".activity-verb")!.textContent).toBe("Ran");
  expect(failed.querySelector(".activity-message")!.textContent).toBe("src/a.ts(1,1): error TS2304: Cannot find name 'x'.");
});

it("says which of several calls failed", async () => {
  await render(presentation(), [commit, activity([{ kind: Kind.COMMAND, calls: 2, failed: 1, itemized: [1, 2] }])]);
  expect(el.querySelector(".activity-message")!.textContent).toBe("npm run typecheck: src/a.ts(1,1): error TS2304: Cannot find name 'x'.");
  expect(el.querySelector(".activity-failed")!.textContent).toBe("1 failed");
});

it("shows an effect's card in its row without a click, and says the commit again only when closed", async () => {
  await render();
  const details = row("commit").querySelector<HTMLDetailsElement>(":scope > details")!;
  expect(details.open).toBe(true);
  // In the row, not below the script's card.
  expect(row("commit").querySelector(".tool-commits")).not.toBeNull();
  expect(el.querySelectorAll(".tool-commits")).toHaveLength(1);
  expect(summaryOf("commit")).toBe("");
  // Its calls stay one click further.
  expect(row("commit").querySelector<HTMLDetailsElement>(".activity-calls")!.open).toBe(false);
  // ...and are not built until that click.
  expect(row("commit").querySelector(".script-call")).toBeNull();
  expect(row("commit").querySelector(".activity-calls > summary")!.textContent).toBe("1 call");
  await toggle(details, false);
  expect(summaryOf("commit")).toBe("abc1234 Fix it");
  // Other rows wait for their click.
  for (const kind of ["explore", "command", "tool"]) expect(row(kind).querySelector<HTMLDetailsElement>(":scope > details")!.open, kind).toBe(false);
});

it("totals several cards on the row instead of repeating one", async () => {
  const second = packEffect(create(CommitSchema, { hash: "def5678abc", branch: "main", subject: "And again", author: "A", email: "a@x", date: new Date().toISOString(), files: [], added: 1, removed: 0 }));
  const report = (passed: number, failed: number) => packEffect(create(TestReportSchema, { runner: Runner.VITEST, passed, failed, skipped: 0, durationMs: 5, suites: [] }));
  await render(presentation(), [commit, second, report(7, 0), report(3, 1), activity([{ kind: Kind.COMMIT, calls: 2, itemized: [3] }, { kind: Kind.TEST, calls: 2, itemized: [2] }])]);
  expect(summaryOf("commit")).toBe("2 commits on main");
  expect(summaryOf("test")).toBe("2 runs · 10 passed, 1 failed");
  expect(row("test").querySelectorAll(".test-results-card")).toHaveLength(2);
  // One report is its own card's to say.
  await render(presentation(), [report(7, 0), activity([{ kind: Kind.TEST, calls: 1, itemized: [2] }])]);
  expect(row("test").querySelector<HTMLDetailsElement>(":scope > details")!.open).toBe(true);
  expect(summaryOf("test")).toBe("");
});

it("says one push whole on its row, and shows several as their push lines", async () => {
  const group = { kind: Kind.PUSH, calls: 1, itemized: [3] };
  await render(presentation(), [push("main", "4f1c2ab9d0"), activity([group])]);
  expect(summaryOf("push")).toBe("1 commit to origin/main 4f1c2ab..9b2e41f");
  expect(row("push").querySelector(".activity-range")!.textContent).toBe("4f1c2ab..9b2e41f");
  // Nothing left for a push line to add: the row opens to its calls.
  expect(row("push").querySelector<HTMLDetailsElement>(":scope > details")!.open).toBe(false);
  await openRow("push");
  expect(row("push").querySelector(".push-line")).toBeNull();
  expect(names(row("push"))).toEqual(["bash"]);

  await render(presentation(), [push("main", "4f1c2ab9d0"), push("release"), activity([group])]);
  expect(row("push").querySelector<HTMLDetailsElement>(":scope > details")!.open).toBe(true);
  expect([...row("push").querySelectorAll(".push-line")].map((line) => line.getAttribute("aria-label"))).toEqual(["Pushed 1 commit to origin/main", "Pushed 1 commit to origin/release"]);
  expect(summaryOf("push")).toBe("");
  // Closed, the one commit pushed twice counts once.
  await toggle(row("push").querySelector<HTMLDetailsElement>(":scope > details")!, false);
  expect(summaryOf("push")).toBe("1 commit to origin/main, origin/release");
});

it("shows a few messages without a click, and keeps many behind the row", async () => {
  const group = { kind: Kind.MESSAGE, calls: 1, itemized: [4] };
  await render(presentation(), [sent("docs"), sent("tests"), activity([group])]);
  expect(row("message").querySelector<HTMLDetailsElement>(":scope > details")!.open).toBe(true);
  expect(row("message").querySelectorAll(".message-card")).toHaveLength(2);
  expect(summaryOf("message")).toBe("");
  // A fresh card: the row above was open, so it stays built.
  await act(async () => root.render(null));
  await render(presentation(), [...["a", "b", "c", "d", "e"].map(sent), activity([group])]);
  expect(row("message").querySelector<HTMLDetailsElement>(":scope > details")!.open).toBe(false);
  expect(summaryOf("message")).toBe("a, b, c, d, e");
  // Behind the row means not built until it opens.
  expect(row("message").querySelectorAll(".message-card")).toHaveLength(0);
  await openRow("message");
  expect(row("message").querySelectorAll(".message-card")).toHaveLength(5);
});

it("keeps what failed in view until the row's calls say it", async () => {
  const commands = [{ command: "rg -n foo src", exit: 0, call: 1 }, { command: "npm run typecheck", exit: 2, call: 2 }];
  await render(presentation(), [activity([
    { kind: Kind.COMMAND, calls: 2, failed: 1, itemized: [1, 2], commands },
    { kind: Kind.TOOL, name: "bash", calls: 1, failed: 1, itemized: [2] },
  ])]);
  const message = (kind: string) => row(kind).querySelector(".activity-message")?.textContent;
  expect(message("command")).toContain("error TS2304");
  // Opened to its command list, the row still says what failed; its calls take over.
  await toggle(row("command").querySelector<HTMLDetailsElement>(":scope > details")!, true);
  expect(row("command").querySelector(".activity-detail > .activity-message")!.textContent).toContain("error TS2304");
  await toggle(row("command").querySelector<HTMLDetailsElement>(".activity-calls")!, true);
  expect(message("command")).toBeUndefined();
  // A row that opens straight to its calls hands over at once.
  expect(message("tool")).toContain("error TS2304");
  await toggle(row("tool").querySelector<HTMLDetailsElement>(":scope > details")!, true);
  expect(message("tool")).toBeUndefined();
});

it("lists an exploration's actions, the verb once for a run, and how many more", async () => {
  await render();
  await openRow("explore");
  const verbs = () => [...el.querySelectorAll('.activity-row[data-kind="explore"] .activity-explore-verb')].map((v) => v.textContent);
  expect(verbs()).toEqual(["Read", "Search"]);
  await render(presentation(), [activity([{ ...groups[0], exploreOmitted: 5 }])]);
  expect(rows()[0]).toEqual(["Explored", "1 file, 1 search, 5 more"]);
  await openRow("explore");
  expect(el.querySelector(".activity-omitted")!.textContent).toBe("5 more actions");
});

it("draws the heading alone, its effects below it, for a result without the activity effect", async () => {
  await render(presentation(), [commit]);
  expect(el.querySelector(".activity-list")).toBeNull();
  expect(el.querySelectorAll(".script-tab")).toHaveLength(1);
  expect(el.querySelectorAll(".tool-commits")).toHaveLength(1);
});

it("lists an edit's files while closed, and the rest on request", async () => {
  const files = Array.from({ length: 6 }, (_, i) => ({ path: `src/f${i}.ts`, added: 1, removed: 0, lines: [] }));
  await render(presentation({ files }), [activity([{ kind: Kind.EDIT, calls: 1, itemized: [0] }])]);
  const paths = () => [...el.querySelectorAll(".activity-file-path")].map((p) => p.textContent);
  expect(paths()).toEqual(["src/f0.ts", "src/f1.ts", "src/f2.ts", "src/f3.ts"]);
  await act(async () => el.querySelector<HTMLButtonElement>(".activity-files-more button")!.click());
  expect(paths()).toHaveLength(6);
  expect(el.querySelector(".activity-files-more")).toBeNull();
});

it("opens every row to the calls behind it, whatever it summarizes first", async () => {
  await render();
  // A closed row or calls list builds no call rows until opened.
  expect(names(row("explore"))).toEqual([]);
  for (const row of el.querySelectorAll(".activity-row")) {
    const details = row.querySelector<HTMLDetailsElement>(":scope > details")!;
    if (!details.open) await toggle(details, true);
    const calls = row.querySelector<HTMLDetailsElement>(".activity-calls");
    // An open row's calls list waits for its own click.
    if (calls) expect(names(row), row.getAttribute("data-kind")!).toEqual([]);
    if (calls) await toggle(calls, true);
    expect(names(row).length, row.getAttribute("data-kind")!).toBeGreaterThan(0);
  }
  const explore = el.querySelector('.activity-row[data-kind="explore"]')!;
  expect(names(explore)).toEqual(["read", "bash"]);
  expect(explore.querySelector(".activity-calls > summary")!.textContent).toBe("2 calls");
});

it("pages a group's calls past the itemized ones from the call log", async () => {
  const log = [...calls, act_("zigbee.list_devices", { zone: "hall" }, "[]"), act_("zigbee.list_devices", { zone: "attic" }, "no such zone", true)];
  const asked = callLog(log);
  await render(presentation(), [activity([{ kind: Kind.TOOL, name: "zigbee.list_devices", calls: 4, failed: 1, itemized: [4, 5] }])]);
  await openRow("tool");
  const row = el.querySelector('.activity-row[data-kind="tool"]')!;
  expect(rows()[0]).toEqual(["Called", "zigbee.list_devices ×4"]);
  expect(row.textContent).not.toMatch(/not (recorded|itemized)/);
  const more = row.querySelector<HTMLButtonElement>(".script-call-more button")!;
  expect(more.textContent).toBe("Show 2 more calls");
  await act(async () => more.click());
  await vi.waitFor(() => expect(names(row)).toHaveLength(4));
  expect(asked).toHaveLength(1);
  // With the script's whole count, so a log of another script under its id is refused.
  expect(asked[0]).toMatchObject({ conversationId: "c1", agent: "root", callId: "s", kind: Kind.TOOL, name: "zigbee.list_devices", offset: 2, expectedTotal: 9 });
  // Paged calls are ordinary rows: they open to their arguments and result.
  const paged = [...row.querySelectorAll<HTMLDetailsElement>(".script-call > details")].at(-1)!;
  await toggle(paged, true);
  expect(row.querySelector('[aria-label="zigbee.list_devices arguments"]')).not.toBeNull();
  expect(row.querySelectorAll(".script-call-failed")).toHaveLength(1);
  expect(row.querySelector(".script-call-more")).toBeNull();
  // Closed and opened again, the row keeps what was paged in and asks nothing again.
  await toggle(row.querySelector<HTMLDetailsElement>(":scope > details")!, false);
  await openRow("tool");
  expect(names(row)).toHaveLength(4);
  expect(row.querySelector('[aria-label="zigbee.list_devices arguments"]')).not.toBeNull();
  expect(asked).toHaveLength(1);
});

it("says why the remaining calls did not load, and keeps the way to retry", async () => {
  const missing = "The call log has no calls of this script: it ran before calls were logged, or its log is gone";
  callLog([], { listExecutionCalls: () => { throw new ConnectError(missing, Code.NotFound); } });
  await render(presentation(), [activity([{ kind: Kind.TOOL, name: "zigbee.list_devices", calls: 4, itemized: [4, 5] }])]);
  await openRow("tool");
  await act(async () => el.querySelector<HTMLButtonElement>(".script-call-more button")!.click());
  await vi.waitFor(() => expect(el.querySelector(".script-call-more-error")).not.toBeNull());
  expect(el.querySelector(".script-call-more-error")!.textContent).toBe(`Could not load the remaining calls: ${missing}`);
  expect(el.querySelector<HTMLButtonElement>(".script-call-more button")!.disabled).toBe(false);
});

it("says what the call log clipped, kept bare, or only counted", async () => {
  callLog([], { listExecutionCalls: () => ({
    total: 2, unrecorded: 1,
    calls: [
      { name: "zigbee.list_devices", arguments: "{\"a\":", argumentsBytes: 70000n, result: "ok", isError: false, ordinal: 6 },
      { name: "zigbee.list_devices", arguments: "", argumentsBytes: 12n, result: "", resultBytes: 3n, bare: true, isError: false, ordinal: 7 },
    ],
  }) });
  await render(presentation(), [activity([{ kind: Kind.TOOL, name: "zigbee.list_devices", calls: 5, itemized: [4, 5] }])]);
  await openRow("tool");
  const row = el.querySelector<HTMLElement>('.activity-row[data-kind="tool"]')!;
  await act(async () => row.querySelector<HTMLButtonElement>(".script-call-more button")!.click());
  await vi.waitFor(() => expect(row.querySelector(".script-call-more-note")).not.toBeNull());
  expect(row.querySelector(".script-call-more-note")!.textContent).toBe("1 more call was only counted: the call log is full.");
  for (const d of row.querySelectorAll<HTMLDetailsElement>(".script-call > details")) await toggle(d, true);
  const args = [...row.querySelectorAll('[aria-label="zigbee.list_devices arguments content"]')].map((n) => n.textContent);
  expect(args.at(-2)).toContain("[clipped: 70,000 bytes in all]");
  expect(args.at(-1)).toContain("[not recorded: the call log is full · 12 bytes]");
});

it("opens every call in order in place, under the rows, and pages the rest into it", async () => {
  const log = [...calls, ...Array.from({ length: 3 }, (_, i) => act_("read", { path: `src/more${i}.ts` }, ""))];
  const asked = callLog(log);
  await render();
  const all = el.querySelector<HTMLDetailsElement>(".activity-more details")!;
  await act(async () => { all.open = true; all.dispatchEvent(new Event("toggle")); });
  const list = all.querySelector(".script-call-list")!;
  await vi.waitFor(() => expect(names(list)).toHaveLength(9));
  expect(asked[0]).toMatchObject({ callId: "s", offset: 6, expectedTotal: 9 });
  expect(asked[0].kind).toBeUndefined();
  expect(list.textContent).not.toMatch(/not (recorded|itemized)/);
});

it("opens a row's calls from a bounded list's count, paging in the rest", async () => {
  const log = [...calls, act_("read", { path: "src/b.ts" }, "")];
  const asked = callLog(log);
  await render(presentation(), [commit, activity([{ kind: Kind.EXPLORE, calls: 3, failed: 0, itemized: [0, 1], exploreOmitted: 2,
    explore: [{ action: { case: "read", value: { path: "src/a.ts" } }, call: 0 }] }])]);
  await openRow("explore");
  const more = row("explore").querySelector<HTMLButtonElement>(".activity-omitted button")!;
  expect(more.textContent).toBe("2 more actions");
  await act(async () => more.click());
  const callsList = row("explore").querySelector<HTMLDetailsElement>(".activity-calls")!;
  expect(callsList.open).toBe(true);
  // The two itemized calls, then what the log returned from where they end.
  await vi.waitFor(() => expect(names(callsList).length).toBeGreaterThan(2));
  expect(asked[0]).toMatchObject({ offset: 2, kind: Kind.EXPLORE });
  // Closed and opened again, the list keeps what was paged in and asks nothing again.
  const paged = names(callsList).length;
  await toggle(callsList, false);
  await toggle(callsList, true);
  expect(names(callsList)).toHaveLength(paged);
  expect(asked).toHaveLength(1);
});
