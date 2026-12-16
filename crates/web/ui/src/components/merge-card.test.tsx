// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { parseMerges, type Commit, type Merge } from "@/lib/chat";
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

const h = (c: string) => c.repeat(40);
const incoming = [
  { hash: h("3"), subject: "Search: highlight matches", author: "Rosa Kim", date: "2026-12-16T10:00:00Z" },
  { hash: h("2"), subject: "Search: rank titles first", author: "Malik Osei", date: "2026-12-16T09:00:00Z" },
];
const merged: Merge = {
  outcome: "merged", from: "feat/search", into: "main", ours: h("a"), theirs: h("3"), base: h("b"), result: h("m"),
  incoming, diverged: [{ hash: h("a"), subject: "Bump the date library" }],
  conflicts: [{ path: "src/a.ts", kind: "content", hunks: 2, resolution: "edited" }],
};
const commit: Commit = {
  hash: h("m"), branch: "main", subject: "Merge branch 'feat/search'", author: "Ada Lovelace", date: "2026-12-16T11:00:00Z",
  files: [{ path: "src/a.ts", status: "modified", added: 5, removed: 1 }], added: 5, removed: 1,
};

it("reads merges from a command's or a script's presentation and drops malformed ones", () => {
  expect(parseMerges(JSON.stringify({ kind: "command", merges: [merged] }))).toEqual([merged]);
  expect(parseMerges(JSON.stringify({ kind: "code_execution", merges: [merged, { ...merged, outcome: "rebased" }, { ...merged, incoming: [{ hash: 1 }] }] }))).toEqual([merged]);
  expect(parseMerges(JSON.stringify({ kind: "diff", merges: [merged] }))).toBeUndefined();
  expect(parseMerges(JSON.stringify({ kind: "command", merges: [] }))).toBeUndefined();
  expect(parseMerges("not json")).toBeUndefined();
});

const render = (merges: Merge[], commits: Commit[] = [], pushed?: string) => act(async () => root.render(
  <TranscriptBlock block={{ key: 1, kind: "tool", text: "", name: "bash", args: '{"command":"git merge feat/search"}', output: "", commits, merges }}
    onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} pushed={pushed} />,
));

it("shows a merge commit as its merge, with the graph, the counts and where it was pushed", async () => {
  await render([merged], [commit], "origin/main");
  expect(el.querySelector(".commit-card")).toBeNull();
  const card = el.querySelector(".tool-commits .merge-card")!;
  expect(card.getAttribute("data-outcome")).toBe("merged");
  const toggle = card.querySelector(".merge-card-toggle")!;
  expect(toggle.getAttribute("aria-label")).toBe("Merged feat/search into main");
  const meta = card.querySelector(".merge-card-meta")!.textContent;
  for (const text of ["mmmmmmm", "2 commits in", "2 authors", "main +1 since fork", "1 conflict resolved", "1 file", "origin/main"])
    expect(meta).toContain(text);
  // One dot per incoming commit, one per commit main gained, the base and the merge.
  expect(card.querySelectorAll(".merge-graph-dot[data-side='from']")).toHaveLength(2);
  expect(card.querySelectorAll(".merge-graph-dot[data-side='into']")).toHaveLength(1);
  expect(card.querySelector(".merge-graph-node")).not.toBeNull();
  // Closed until asked.
  expect(card.querySelector(".merge-card-commits")).toBeNull();
  await act(async () => (toggle as HTMLElement).click());
  expect([...card.querySelectorAll(".merge-card-commit-subject")].map((s) => s.textContent)).toEqual([
    "Search: highlight matches", "Search: rank titles first", "Bump the date library",
  ]);
  expect(card.querySelector(".merge-card-conflict")!.textContent).toContain("combined by hand");
  expect(card.textContent).toContain("src/a.ts");
});

it("opens a stopped merge on what is left to resolve", async () => {
  await render([{ ...merged, outcome: "conflicted", result: undefined, conflicts: [
    { path: "src/a.ts", kind: "content", hunks: 2 }, { path: "src/b.css", kind: "modify/delete", resolution: "theirs" },
  ] }]);
  const card = el.querySelector(".merge-card")!;
  expect(card.querySelector(".merge-card-toggle")!.getAttribute("aria-label")).toBe("Merge of feat/search into main stopped with 1 conflict");
  expect(card.querySelector(".merge-card-meta")!.textContent).toContain("1 conflict to resolve");
  expect(card.querySelector(".merge-graph-node[data-pending]")).not.toBeNull();
  const rows = [...card.querySelectorAll(".merge-card-conflict")];
  expect(rows.map((r) => r.querySelector(".merge-card-conflict-resolution")!.textContent)).toEqual(["unresolved", "took theirs"]);
  expect(card.querySelector(".merge-card-hint")!.textContent).toContain("git merge --abort");
  // Nothing was committed: no hash to copy.
  expect(card.querySelector("[aria-label='Copy merge commit hash']")).toBeNull();
});

it("draws a fast-forward as one line that moved, and folds older commits into a count", async () => {
  const many = Array.from({ length: 10 }, (_, i) => ({ hash: h(i.toString(16)), subject: `Commit ${i}` }));
  await render([{ outcome: "fast_forward", via: "pull", from: "origin/main", into: "main", ours: h("a"), theirs: many[0].hash, result: many[0].hash, incoming: many, incoming_omitted: 5 }]);
  const card = el.querySelector(".merge-card")!;
  expect(card.querySelector(".merge-card-toggle")!.getAttribute("aria-label")).toBe("Fast-forwarded main to origin/main");
  expect(card.querySelector(".merge-card-headline")!.textContent).toBe("Pulled origin/main into main");
  expect(card.querySelector(".merge-card-meta")!.textContent).toContain("15 commits in");
  expect(card.querySelectorAll(".merge-graph-dot")).toHaveLength(6);
  expect(card.querySelector(".merge-graph-more")!.textContent).toBe("+9");
  expect(card.querySelector(".merge-graph-was")).not.toBeNull();
});
