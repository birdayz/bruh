// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create, fromJson, type JsonValue } from "@bufbuild/protobuf";
import { EntrySchema, ToolResultSchema } from "@/gen/bruh/web/v1/web_pb";
import { SkillLoadSchema } from "@/gen/bruh/web/v1/effects_pb";
import { blocksOf, effectsRegistry, packEffect } from "@/lib/chat";
import { TranscriptBlock } from "./transcript";
// A ToolResult in proto3 JSON, as the host writes it (crates/web's effects tests).
import wire from "./skill-result.json";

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

const render = (entries: Parameters<typeof blocksOf>[0]) =>
  act(async () => root.render(<TranscriptBlock block={blocksOf(entries, 0).blocks[0]} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
const summary = (card: Element) => [...card.querySelector(".skill-card-summary")!.children].map((c) => c.textContent);

it("shows the skills tool's load from the host's wire form: name, revision, size, directory, the rest inside", async () => {
  const result = fromJson(ToolResultSchema, wire as unknown as JsonValue, { registry: effectsRegistry });
  await render([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "call", name: "skills", args: JSON.stringify({ action: "load", skill: "code-review" }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: result } }),
  ]);
  const card = el.querySelector(".tool-skills .skill-card")!;
  expect(card.querySelector(".skill-card-header")?.getAttribute("aria-label")).toBe("Skill loaded: code-review");
  expect(summary(card)).toEqual(["Skill loaded", "code-review", "06ddfc9", "8.8 KB", "~/.bruh/skills/code-review"]);
  expect(card.querySelector(".skill-card-revision")?.getAttribute("title")).toBe("SHA-256 06ddfc917b187f7463c5494e4762dc60890c676c319b81d7b1898aed2aba73e3");
  expect(card.querySelector(".skill-card-instructions")).toBeNull();
  await act(async () => card.querySelector<HTMLElement>(".skill-card-header")!.click());
  expect(card.querySelector(".skill-card-description")?.textContent).toBe("Review a change with reviewers that apply the repository's rules.");
  expect(card.querySelector(".skill-card-source")?.textContent).toBe("source /home/demo/.bruh/skills/code-review/SKILL.md");
  expect(card.querySelector(".skill-card-instructions")?.textContent).toBe("# Code review\n\nRun the review from the script tool.");
  // 9000 bytes retained, 46 shown.
  expect(card.querySelector(".skill-card-more")?.textContent).toBe("8.7 KB more retained, not shown");
});

it("shows each skill a script loaded, home as ~, and no count when all is shown", async () => {
  const load = (name: string, size: number, instructions: string) => create(SkillLoadSchema, {
    id: `/home/ada/.bruh/skills/${name}/SKILL.md`, name, directory: `/home/ada/.bruh/skills/${name}`,
    revision: "a".repeat(64), size, instructions,
  });
  await render([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "s", name: "script", args: JSON.stringify({ source: "await skills.load('a')" }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "s", output: "null", presentationJson: JSON.stringify({
      kind: "code_execution", language: "typescript", source: "await skills.load('a')", calls: [], logs: [],
    }), effects: [packEffect(load("ui-copy", 5, "short")), packEffect(load("ä", 2, "ä"))] } } }),
  ]);
  const cards = [...el.querySelectorAll(".tool-skills .skill-card")];
  expect(cards.map(summary)).toEqual([
    ["Skill loaded", "ui-copy", "aaaaaaa", "5 B", "~/.bruh/skills/ui-copy"],
    ["Skill loaded", "ä", "aaaaaaa", "2 B", "~/.bruh/skills/ä"],
  ]);
  await act(async () => cards[1].querySelector<HTMLElement>(".skill-card-header")!.click());
  // "ä" is two bytes: all of it is shown.
  expect(cards[1].querySelector(".skill-card-more")).toBeNull();
  expect(cards[1].querySelector(".skill-card-description")).toBeNull();
});
