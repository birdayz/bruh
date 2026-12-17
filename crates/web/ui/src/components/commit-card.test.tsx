// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create, fromJson, type JsonValue, type MessageInitShape } from "@bufbuild/protobuf";
import { anyPack } from "@bufbuild/protobuf/wkt";
import { EntrySchema, ToolResultSchema } from "@/gen/bruh/web/v1/web_pb";
import { CommitFile_Status, CommitSchema, MergeCommitSchema, PushSchema } from "@/gen/bruh/web/v1/effects_pb";
import { blocksOf, effectsOf, effectsRegistry, packEffect, pushedCommits, pushedLines, type Block, type Commit } from "@/lib/chat";
import { TranscriptBlock } from "./transcript";
// A ToolResult in proto3 JSON, as a browser receives it: crates/web's effects
// tests write it from core's own fixture.
import wire from "./commit-result.json";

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

const commitOf = (init: MessageInitShape<typeof CommitSchema>) => create(CommitSchema, init);
const pushOf = (init: MessageInitShape<typeof PushSchema>) => create(PushSchema, init);
const commit: Commit = commitOf({
  hash: "4f1c2ab9d0e17c3b5a8f6e2d1c0b9a8f7e6d5c4b", branch: "main", subject: "Keep the panel open",
  body: "Close only when focus leaves.", author: "Ada Lovelace", date: "2026-12-13T02:30:00+01:00",
  files: [
    { path: "a.ts", status: CommitFile_Status.MODIFIED, added: 6, removed: 1 },
    { path: "b.ts", status: CommitFile_Status.RENAMED, from: "old.ts", added: 1, removed: 1 },
    { path: "logo.png", status: CommitFile_Status.ADDED },
  ],
  added: 7, removed: 2,
});
const block = (rest: Partial<Block>): Block => ({ key: 1, kind: "tool", text: "", name: "bash", args: '{"command":"git commit"}', output: "", ...rest });

it("reads the effects of the kinds it knows and skips the rest", () => {
  const push = pushOf({ remote: "origin", branch: "main", to: commit.hash, commits: [commit.hash] });
  const unknown = anyPack(MergeCommitSchema, create(MergeCommitSchema, { hash: "x" }));
  const broken = { ...packEffect(commit), value: new Uint8Array([0xff]) };
  expect(effectsOf([packEffect(commit), unknown, broken, packEffect(push)])).toEqual({ commits: [commit], pushes: [push] });
  expect(effectsOf([])).toEqual({});
});

it("shows each commit under its tool call: subject, short hash, branch, author, files and counts", async () => {
  await act(async () => root.render(
    <TranscriptBlock block={block({ args: '{"command":"git commit -m x"}', output: "[main 4f1c2ab] Keep the panel open", commits: [commit] })}
      onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />,
  ));
  const card = el.querySelector(".tool-commits .commit-card")!;
  const header = card.querySelector('[aria-label^="Commit 4f1c2ab"]')!;
  expect(header.textContent).toContain("Keep the panel open");
  expect(header.textContent).toContain("main");
  expect(header.textContent).toContain("Ada Lovelace");
  expect(header.textContent).toContain("3 files");
  // The plus and minus are icons; the counts are the text.
  expect(header.querySelector(".text-green-600")?.textContent).toBe("7");
  expect(header.querySelector(".text-red-600")?.textContent).toBe("2");
  expect(card.querySelector("[data-slot='avatar']")?.textContent).toBe("AL");
  // A dated commit says when, relatively; an undated one says nothing.
  expect(header.querySelector("time")).not.toBeNull();
  await act(async () => (header as HTMLElement).click());
  const files = [...card.querySelectorAll(".font-mono.text-xs.truncate")].map((path) => path.textContent);
  expect(files).toEqual(["a.ts", "old.ts → b.ts", "logo.png"]);
  expect(card.textContent).toContain("binary");
  expect(card.textContent).toContain("Close only when focus leaves.");
});

it("shows a script's commits under the script, from its effects", async () => {
  const entries = [
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "s", name: "script", args: JSON.stringify({ source: "await bash('git commit -m x')" }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "s", output: "ok", presentationJson: JSON.stringify({
      kind: "code_execution", language: "typescript", source: "await bash('git commit -m x')", calls: [],
    }), effects: [packEffect(commit)] } } }),
  ];
  const [block] = blocksOf(entries, 0).blocks;
  await act(async () => root.render(
    <TranscriptBlock block={block} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />,
  ));
  expect(el.querySelector(".script-workbench")).not.toBeNull();
  expect(el.querySelector('.tool-commits [aria-label^="Commit 4f1c2ab"]')?.textContent).toContain("Keep the panel open");
});

it("reads the host's wire form: totals over every file, omitted files counted, a summary-only commit", async () => {
  const result = fromJson(ToolResultSchema, wire as unknown as JsonValue, { registry: effectsRegistry });
  const entries = [
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "call", name: "bash", args: '{"command":"git commit"}' } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: result } }),
  ];
  const [shown] = blocksOf(entries, 0).blocks;
  expect(shown.commits?.map((c) => c.subject)).toEqual(["Add the parser", "Summary only"]);
  expect(shown.pushes?.[0]).toMatchObject({ remote: "origin", branch: "main", commitsOmitted: 3 });
  await act(async () => root.render(
    <TranscriptBlock block={shown} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />,
  ));
  const [full, bare] = [...el.querySelectorAll(".tool-commits .commit-card")];
  const header = full.querySelector('[aria-label^="Commit 1a2b3c4"]')!;
  expect(header.textContent).toContain("5 files");
  expect(header.querySelector(".text-green-600")?.textContent).toBe("30");
  expect(header.querySelector(".text-red-600")?.textContent).toBe("5");
  await act(async () => (header as HTMLElement).click());
  expect(full.textContent).toContain("2 more files");
  expect(full.textContent).toContain("old.rs → moved.rs");
  expect(bare.querySelector('[aria-label^="Commit 5e6f7a8"]')?.textContent).toContain("Summary only");
  expect(bare.querySelector("[data-slot='avatar']")).toBeNull();
  expect(bare.querySelector("time")).toBeNull();
  expect(bare.textContent).not.toContain("Invalid");
});

it("still counts a commit's files and totals when none of them could be listed", async () => {
  const bare = commitOf({ hash: "9a8b7c6d5e", branch: "main", subject: "Vendor it", author: "Ada", filesOmitted: 305, added: 9000, removed: 12 });
  await act(async () => root.render(
    <TranscriptBlock block={block({ commits: [bare] })} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />,
  ));
  const card = el.querySelector(".commit-card")!;
  const header = card.querySelector('[aria-label^="Commit 9a8b7c6"]')!;
  expect(header.textContent).toContain("305 files");
  expect(header.querySelector(".text-green-600")?.textContent).toBe("9000");
  await act(async () => (header as HTMLElement).click());
  expect(card.textContent).toContain("305 files not listed");
});

it("dates a commit relatively: minutes, hours, then days", async () => {
  vi.useFakeTimers({ toFake: ["Date"] });
  try {
    const shown = async (date: string) => {
      vi.setSystemTime(new Date("2026-12-13T12:00:00Z"));
      await act(async () => root.render(
        <TranscriptBlock block={block({ commits: [{ ...commit, date }] })} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />,
      ));
      return el.querySelector(".commit-card time")?.textContent;
    };
    expect(await shown("2026-12-13T11:55:00Z")).toBe("5 minutes ago");
    expect(await shown("2026-12-13T09:00:00Z")).toBe("3 hours ago");
    expect(await shown("2026-12-10T12:00:00Z")).toBe("3 days ago");
  } finally {
    vi.useRealTimers();
  }
});

it("marks every card of the conversation a push covered", async () => {
  // A commit shown by one call, pushed by a later one; a summary-only hash
  // matches the full one it abbreviates.
  const later = { ...commit, hash: "5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c2d3e4f", subject: "Not pushed" };
  const shown = block({ args: '{"command":"git commit -qm x"}', commits: [commit, later] });
  const pushing = block({ key: 2, args: '{"command":"git push -q"}',
    pushes: [pushOf({ remote: "origin", branch: "main", from: "0".repeat(40), to: commit.hash, commits: [commit.hash] })] });
  const pushed = pushedCommits([shown, pushing]);
  expect(pushedLines(shown, pushed)).toBe("origin/main\n");
  expect(pushedLines(pushing, pushed)).toBeUndefined();
  expect(pushedLines({ ...shown, commits: [{ ...commit, hash: "4f1c2ab" }] }, pushed)).toBe("origin/main");
  await act(async () => root.render(<>
    <TranscriptBlock block={shown} pushed={pushedLines(shown, pushed)} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />
    <TranscriptBlock block={pushing} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />
  </>));
  const [first, second] = [...el.querySelectorAll(".commit-card")];
  expect(first.hasAttribute("data-pushed")).toBe(true);
  expect(first.querySelector(".commit-card-pushed")?.textContent).toBe("origin/main");
  expect(second.hasAttribute("data-pushed")).toBe(false);
  // The push itself: under its call, as one line.
  const line = el.querySelector(".push-line")!;
  expect(line.getAttribute("aria-label")).toBe("Pushed 1 commit to origin/main");
  expect(line.textContent).toContain("0000000..4f1c2ab");
  // A new branch has no from.
  await act(async () => root.render(
    <TranscriptBlock block={{ ...pushing, pushes: [pushOf({ remote: "origin", branch: "topic", to: commit.hash, commits: [commit.hash], commitsOmitted: 2 })] }}
      onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />,
  ));
  expect(el.querySelector(".push-line")?.textContent).toContain("Pushed 3 commits to origin/topic");
  expect(el.querySelector(".push-line")?.textContent).toContain("new branch at 4f1c2ab");
});

it("shows each of a script's pushes to one branch, and updates them in place", async () => {
  const entries = (tos: string[]) => [
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "s", name: "script", args: JSON.stringify({ source: "await bash('git push')" }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "s", output: "ok", presentationJson: JSON.stringify({
      kind: "code_execution", language: "typescript", source: "await bash('git push')", calls: [],
    }), effects: tos.map((to, i) => packEffect(pushOf({ remote: "origin", branch: "main", from: (i ? tos[i - 1] : "0".repeat(40)), to, commits: [to] }))) } } }),
  ];
  const render = async (tos: string[]) => {
    const [block] = blocksOf(entries(tos), 0).blocks;
    await act(async () => root.render(<TranscriptBlock block={block} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
    return [...el.querySelectorAll(".push-line .push-line-range")].map((range) => range.textContent);
  };
  const [a, b, c] = ["a", "b", "c"].map((x) => x.repeat(40));
  expect(await render([a, b])).toEqual(["0000000..aaaaaaa", "aaaaaaa..bbbbbbb"]);
  expect(await render([a, c])).toEqual(["0000000..aaaaaaa", "aaaaaaa..ccccccc"]);
});

it("reads a file status this build has no name for as a modification", async () => {
  const odd = commitOf({ hash: "abcdef1", subject: "Odd", author: "Ada", files: [{ path: "x.ts", status: 99 as CommitFile_Status, added: 1, removed: 0 }] });
  await act(async () => root.render(
    <TranscriptBlock block={block({ commits: [odd] })} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />,
  ));
  await act(async () => el.querySelector<HTMLElement>('[aria-label^="Commit abcdef1"]')!.click());
  const status = [...el.querySelectorAll(".commit-card .font-mono.text-xs")].find((s) => s.textContent === "M");
  expect(status?.className).toContain("text-yellow-600");
});
