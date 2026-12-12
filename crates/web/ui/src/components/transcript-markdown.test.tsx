// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Block } from "@/lib/chat";
import { TranscriptBlock } from "./transcript";

let root: Root;
let container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});
async function render(block: Block) {
  await act(async () => root.render(<TranscriptBlock block={block} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
  await act(async () => new Promise(resolve => setTimeout(resolve, 0)));
}

it("lets the keyboard reach wide code: the scrolling box is a labelled, focusable group", async () => {
  await render({ key: 1, kind: "assistant", text: "```ts\nconst wide = 1;\n```\n\n```\nplain\n```" });
  const bodies = [...container.querySelectorAll<HTMLElement>('[data-streamdown="code-block-body"]')];
  expect(bodies).toHaveLength(2);
  expect(bodies.map(body => body.getAttribute("tabindex"))).toEqual(["0", "0"]);
  expect(bodies.map(body => body.getAttribute("role"))).toEqual(["group", "group"]);
  expect(bodies[0].getAttribute("aria-label")).toBe("ts code");
  expect(bodies[1].getAttribute("aria-label")).toBe("Code");
  // Inline code is not a block, and stays inline.
  await render({ key: 1, kind: "assistant", text: "Use `npm test` here." });
  expect(container.querySelector('[data-streamdown="code-block"]')).toBeNull();
  expect(container.querySelector('[data-streamdown="inline-code"]')?.hasAttribute("tabindex")).toBe(false);
});

it("labels read-only task-list checkboxes and keeps their state", async () => {
  await render({ key: 1, kind: "assistant", text: "- [x] shipped\n- [ ] pending" });
  const boxes = [...container.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')];
  expect(boxes.map(box => box.checked)).toEqual([true, false]);
  expect(boxes.every(box => box.disabled && box.getAttribute("aria-label") === "Done")).toBe(true);
});

it("shows how a call stands in its heading, in words for assistive technology", async () => {
  const call = { key: 2, kind: "tool" as const, text: "", name: "bash", args: '{"command":"ls"}' };
  await render({ ...call, startedAt: performance.now() });
  expect(container.querySelector(".tool-heading")?.getAttribute("data-status")).toBe("input-available");
  expect(container.querySelector(".tool-spinner")).not.toBeNull();
  expect(container.querySelector(".tool-status .sr-only")?.textContent).toBe("Running");
  await render({ ...call, output: "a\nb", elapsed: 12 });
  expect(container.querySelector(".tool-card")?.getAttribute("data-status")).toBe("output-available");
  expect(container.querySelector(".tool-status .sr-only")?.textContent).toBe("Completed");
  await render({ ...call, output: "boom", isError: true });
  expect(container.querySelector(".tool-status .sr-only")?.textContent).toBe("Error");
  expect(container.querySelector(".tool-spinner")).toBeNull();
});

it("puts copy beside a bubble, not under it, and under an assistant message", async () => {
  await render({ key: 4, kind: "user", text: "Please run the tests" });
  const turn = container.querySelector(".user-turn")!;
  expect([...turn.children].map(child => child.className.split(" ").pop())).toEqual(["message-actions", "user-bubble"]);
  expect(turn.querySelector('[aria-label="Copy message"]')).not.toBeNull();
  await render({ key: 5, kind: "assistant", text: "Done." });
  expect(container.querySelector(".user-turn")).toBeNull();
  expect(container.querySelector(".assistant-message > .message-actions [aria-label=\"Copy message\"]")).not.toBeNull();
});

it("keeps multi-field arguments, previews long results and expands them without losing lines", async () => {
  const args = { command: "ls", timeoutMs: 2000 };
  const lines = Array.from({ length: 41 }, (_, i) => "line " + (i + 1));
  await render({ key: 6, kind: "tool", text: "", name: "bash", args: JSON.stringify(args), output: lines.join("\n") });
  await act(async () => container.querySelector<HTMLButtonElement>(".tool-heading")!.click());
  expect(container.querySelector('[aria-label="bash command"]')).toBeNull();
  expect(container.querySelector('[aria-label="bash arguments content"]')?.textContent).toContain('"timeoutMs": 2000');
  const result = container.querySelector('[aria-label="bash result"]')!;
  expect(result.querySelector("pre")?.textContent).toBe(lines.slice(0, 40).join("\n"));
  await act(async () => result.querySelector<HTMLButtonElement>('[aria-expanded="false"]')!.click());
  expect(result.querySelector("pre")?.textContent).toBe(lines.join("\n"));
});

it("labels failed output as an error rather than a result", async () => {
  await render({ key: 7, kind: "tool", text: "", name: "read", args: "{}", output: "No file", isError: true });
  await act(async () => container.querySelector<HTMLButtonElement>(".tool-heading")!.click());
  expect(container.querySelector('[aria-label="read result"]')).toBeNull();
  expect(container.querySelector('[aria-label="read error"] pre')?.textContent).toBe("No file");
});

it("opens a call into labelled Command and Result sections, and says when there is no output", async () => {
  await render({ key: 3, kind: "tool", text: "", name: "bash", args: '{"command":"true"}', output: "" });
  await act(async () => container.querySelector<HTMLButtonElement>(".tool-heading")!.click());
  expect(container.querySelector('[aria-label="bash command"]')?.textContent).toContain("true");
  expect(container.querySelector('[aria-label="bash result"]')).toBeNull();
  expect(container.querySelector(".tool-empty")?.textContent).toBe("No output");
});
