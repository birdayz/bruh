// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create } from "@bufbuild/protobuf";
import { EntrySchema } from "@/gen/bruh/web/v1/web_pb";
import { agentSpawns, blocksOf } from "@/lib/chat";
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

const block = (name: string, args: unknown, presentation?: unknown, isError = false) => blocksOf([
  create(EntrySchema, { kind: { case: "toolCall", value: { id: "a", name, args: JSON.stringify(args) } } }),
  create(EntrySchema, { kind: { case: "toolResult", value: { id: "a", output: "started", isError, presentationJson: presentation ? JSON.stringify(presentation) : undefined } } }),
], 0).blocks[0];

const render = (b: ReturnType<typeof block>) =>
  act(async () => root.render(<TranscriptBlock block={b} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={(name) => (name === "reviewer" ? "rgb(1, 2, 3)" : "")} />));

it("reads an agents create call and a script's spawns, and nothing else", () => {
  expect(agentSpawns(block("agents", { action: "create", name: "reviewer", task: "Review it", model: "m", provider: { type: "anthropic", name: "work" }, tools: ["bash", "read"] }))).toEqual([
    { name: "reviewer", task: "Review it", model: "m", provider: "anthropic/work", tools: ["bash", "read"] },
  ]);
  expect(agentSpawns(block("agents", { action: "send", to: "reviewer", message: "hi" }))).toEqual([]);
  const script = block("script", { source: "x" }, {
    kind: "code_execution", language: "typescript", source: "x", logs: [], calls: [
      { name: "agents.spawn", arguments: JSON.stringify({ name: "a", task: "one" }), result: "{}", is_error: false },
      { name: "bash", arguments: JSON.stringify({ command: "ls" }), result: "", is_error: false },
      { name: "agents.spawn", arguments: JSON.stringify({ name: "b" }), result: "taken", is_error: true },
    ],
  });
  expect(agentSpawns(script)).toEqual([{ name: "a", task: "one" }, { name: "b", failed: true, error: "taken" }]);
});

it("shows the agent under its call: name in its colour, model, instructions, tools", async () => {
  await render(block("agents", { action: "create", name: "reviewer", task: "Review the diff.\nBe strict.", model: "claude-opus-5", effort: "high", tools: ["bash", "read"] }));
  const card = el.querySelector(".tool-agents .agent-card") as HTMLElement;
  expect(card.style.borderLeftColor).toBe("rgb(1, 2, 3)");
  expect(card.textContent).toContain("reviewer");
  expect(card.textContent).toContain("claude-opus-5");
  expect(card.textContent).toContain("high effort");
  expect(card.querySelector(".agent-card-task p")?.textContent).toBe("Review the diff.\nBe strict.");
  expect([...card.querySelectorAll(".font-mono")].map((b) => b.textContent)).toEqual(["claude-opus-5", "bash", "read"]);
});

it("says when the start failed, and when the agent runs on its creator's model", async () => {
  await render({ ...block("agents", { action: "create", name: "helper" }, undefined, true), output: "Name already taken" });
  const card = el.querySelector(".agent-card")!;
  expect(card.getAttribute("data-failed")).toBe("true");
  expect(card.textContent).toContain("Start failed");
  expect(card.querySelector(".agent-card-error")?.textContent).toBe("Name already taken");
  await render(block("agents", { action: "create", name: "helper" }));
  expect(el.querySelector(".agent-card")?.textContent).toContain("creator's model");
  // Knowing the creator's model, the card names it, marked inherited.
  await act(async () => root.render(
    <TranscriptBlock block={block("agents", { action: "create", name: "helper" })} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} creatorModel="claude-opus-5" creatorEffort="high" />,
  ));
  const text = el.querySelector(".agent-card")?.textContent ?? "";
  expect(text).toContain("claude-opus-5");
  expect(text).toContain("inherited");
  expect(text).toContain("high effort");
  expect(text).not.toContain("creator's model");
});

it("keeps a failed start's reason next to the right agent even when the script succeeds", async () => {
  const reason = "plan/default has no model `no-such-model`";
  const error = reason + " (have: " + "model-a, ".repeat(40) + "model-z)";
  await render(block("script", { source: "x" }, {
    kind: "code_execution", language: "typescript", source: "x", logs: [], calls: [
      { name: "agents.spawn", arguments: JSON.stringify({ name: "a" }), result: "queued", is_error: false },
      { name: "agents.spawn", arguments: JSON.stringify({ name: "b" }), result: error, is_error: true },
      { name: "agents", arguments: JSON.stringify({ action: "create", name: "c" }), result: "bad name", is_error: true },
    ],
  }));
  expect(el.querySelectorAll(".tool-agents")).toHaveLength(1);
  const [a, b, c] = el.querySelectorAll(".agent-card");
  expect(a.querySelector(".agent-card-error")).toBeNull();
  expect(c.querySelector(".agent-card-error")?.textContent).toBe("bad name");
  const detail = b.querySelector(".agent-card-error p")!;
  expect(detail.textContent).toBe(reason + "…");
  const toggle = b.querySelector("button")!;
  expect(toggle.textContent).toBe("Show full error");
  await act(async () => toggle.click());
  expect(detail.textContent).toBe(error);
  expect(toggle.getAttribute("aria-expanded")).toBe("true");
  await act(async () => toggle.click());
  expect(detail.textContent).not.toContain("model-z");
});

it("previews long tasks and keeps settings separate", async () => {
  const task = "One\nTwo\nThree\nFour";
  await render(block("agents", { action: "create", name: "worker", task, provider: { type: "plan" }, model: "m", computer: "builder", cwd: "/workspace", tools: [] }));
  const card = el.querySelector(".agent-card")!;
  expect(card.textContent).toContain("plan/default");
  expect(card.textContent).not.toContain("Four");
  expect(card.textContent).toContain("builder");
  expect(card.textContent).toContain("/workspace");
  expect(card.textContent).toContain("No inherited tools");
  await act(async () => card.querySelector("button")!.click());
  expect(card.querySelector(".agent-card-task p")?.textContent).toBe(task);
});
