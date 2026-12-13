// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { create } from "@bufbuild/protobuf";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { initialState, reduce } from "@/lib/chat";
import type { Block } from "@/lib/chat";
import { SnapshotSchema } from "@/gen/bruh/web/v1/web_pb";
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

const show = (block: Block, showIdentity = true) =>
  act(async () => root.render(
    <TranscriptBlock block={block} onPreview={() => {}} showIdentity={showIdentity} speaker={null} colorOf={() => ""} />,
  ));
const trigger = () => el.querySelector<HTMLElement>(".assistant-reasoning [data-slot='collapsible-trigger']")!;
const open = () => el.querySelector(".assistant-reasoning [data-slot='collapsible']")!.getAttribute("data-state");

it("says Thinking while it streams, then the measured time, or just Thought, and stays closed until opened", async () => {
  await show({ key: 1, kind: "reasoning", text: "Planning.", streaming: true });
  expect(trigger().textContent).toContain("Thinking...");
  expect(open()).toBe("closed");
  await show({ key: 1, kind: "reasoning", text: "Planning.", thinkingMs: 2400 });
  expect(trigger().textContent).toBe("Thought for 2.4s");
  expect(open()).toBe("closed");
  await show({ key: 2, kind: "reasoning", text: "Planning.", thinkingMs: 850 });
  expect(trigger().textContent).toBe("Thought for 850ms");
  await show({ key: 3, kind: "reasoning", text: "Planning." });
  expect(trigger().textContent).toBe("Thought");
  await act(async () => trigger().click());
  expect(open()).toBe("open");
});

it("puts no name above the main agent's turns", async () => {
  await show({ key: 1, kind: "assistant", text: "Answer." });
  expect(el.querySelector(".assistant-identity")).toBeNull();
  expect(el.textContent).not.toContain("bruh");
  await show({ key: 2, kind: "reasoning", text: "Plan.", thinkingMs: 10 });
  expect(el.querySelector(".assistant-identity")).toBeNull();
});

it("keeps the time a snapshot's reasoning entry carries", () => {
  const state = reduce(initialState, {
    type: "snapshot",
    snapshot: create(SnapshotSchema, {
      conversationId: "c1",
      agents: [{ status: { name: "root" }, transcript: [{ kind: { case: "reasoning", value: { text: "Plan.", thinkingMs: 1500n } } }] }],
    }),
  });
  expect(state.agents[0].blocks.map((b) => [b.text, b.thinkingMs])).toEqual([["Plan.", 1500]]);
});
