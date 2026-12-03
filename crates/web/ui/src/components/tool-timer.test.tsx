// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Block } from "@/lib/chat";
import { TranscriptBlock } from "./transcript";

let root: Root;
let container: HTMLDivElement;
const pending = (key = 1, startedAt = 0): Block => ({ key, kind: "tool", text: "", name: "bash", args: '{"command":"sleep 60"}', startedAt });
const times = () => [...container.querySelectorAll(".tool-heading-elapsed")].map(node => node.textContent);
async function render(...blocks: Block[]) {
  await act(async () => root.render(<>{blocks.map(block => <TranscriptBlock key={block.key} block={block} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />)}</>));
}
async function advance(ms: number) {
  await act(async () => { vi.advanceTimersByTime(ms); });
}

beforeEach(() => {
  vi.useFakeTimers();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("counts up in a collapsed heading after one second, using the completed-duration format", async () => {
  await render(pending());
  expect(container.querySelector(".tool-heading")!.getAttribute("data-state")).toBe("closed");
  expect(times()).toEqual([]);
  await advance(900);
  expect(times()).toEqual([]);
  await advance(100);
  expect(times()).toEqual(["1.0s"]);
  await advance(1400);
  expect(times()).toEqual(["2.4s"]);
  vi.setSystemTime(Date.now() - 60_000);
  await advance(60_600);
  expect(times()).toEqual(["1m03s"]);
});

it("keeps parallel timers independent and preserves elapsed time when an agent's cards remount", async () => {
  const first = pending();
  await render(first);
  await advance(1500);
  const second = pending(2, performance.now());
  await render(first, second);
  await advance(1000);
  expect(times()).toEqual(["2.5s", "1.0s"]);
  await render();
  expect(vi.getTimerCount()).toBe(0);
  await advance(2000);
  await render(first, second);
  expect(times()).toEqual(["4.5s", "3.0s"]);
});

it.each([false, true])("stops on a result (isError=%s) and retains the reported duration", async isError => {
  const block = pending();
  await render(block);
  await advance(2500);
  expect(times()).toEqual(["2.5s"]);
  await render({ ...block, output: "", isError, elapsed: 2100 });
  expect(times()).toEqual(["2.1s"]);
  expect(vi.getTimerCount()).toBe(0);
  await advance(10_000);
  expect(times()).toEqual(["2.1s"]);
});

it("stops even when a result has no duration and never starts a timer for settled history", async () => {
  const intervals = vi.spyOn(window, "setInterval");
  const block = pending();
  await render(block);
  await advance(1500);
  expect(times()).toEqual(["1.5s"]);
  await render({ ...block, output: "" });
  expect(times()).toEqual([]);
  expect(vi.getTimerCount()).toBe(0);
  await render({ ...pending(2), startedAt: undefined, output: "done", elapsed: 15 });
  expect(times()).toEqual(["15ms"]);
  expect(intervals).toHaveBeenCalledOnce();
});

it("ticks once a second once only whole seconds are shown", async () => {
  const intervals = vi.spyOn(window, "setInterval");
  await render(pending());
  await advance(59_900);
  expect(intervals.mock.calls.map(call => call[1])).toEqual([100]);
  await advance(1_200);
  expect(times()).toEqual(["1m01s"]);
  expect(intervals.mock.calls.map(call => call[1])).toEqual([100, 1000]);
  expect(vi.getTimerCount()).toBe(1);
  await advance(1_000);
  expect(times()).toEqual(["1m02s"]);
});
