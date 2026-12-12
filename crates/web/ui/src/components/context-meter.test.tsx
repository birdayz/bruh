// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { create } from "@bufbuild/protobuf";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AgentStatusSchema } from "@/gen/bruh/web/v1/web_pb";
import { ContextMeter, contextTone } from "./context-meter";

let root: Root;
let container: HTMLDivElement;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class {
    observe() {}
    unobserve() {}
    disconnect() {}
  });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

const status = (contextTokens?: bigint, contextWindow?: bigint) =>
  create(AgentStatusSchema, { contextTokens, contextWindow });

it("tints the meter from 70% and again from 90% of the window", () => {
  expect(contextTone(69_999, 100_000)).toBeUndefined();
  expect(contextTone(70_000, 100_000)).toBe("warning");
  expect(contextTone(89_999, 100_000)).toBe("warning");
  expect(contextTone(90_000, 100_000)).toBe("critical");
  expect(contextTone(120_000, 100_000)).toBe("critical");
});

it.each([
  [32_000n, undefined, "25%"],
  [100_000n, "warning", "78.1%"],
  [120_000n, "critical", "93.8%"],
])("names the measured level: %s tokens of 128000", async (tokens, tone, percent) => {
  await act(async () => root.render(<ContextMeter status={status(tokens, 128_000n)} />));
  const trigger = container.querySelector<HTMLButtonElement>(".context-trigger")!;
  expect(trigger.textContent).toBe(percent);
  expect(trigger.getAttribute("aria-label")).toBe(`Context usage ${percent}`);
  expect(trigger.getAttribute("data-level")).toBe(tone ?? null);
});

it.each([
  [undefined, "This provider has not reported context capacity."],
  [status(undefined, 128_000n), "Context capacity: 128,000 tokens. Usage appears after the first model response."],
  [status(1_000n, undefined), "This provider has not reported context capacity."],
])("labels unknown usage or capacity as unknown", async (value, reason) => {
  await act(async () => root.render(<ContextMeter status={value} />));
  const unknown = container.querySelector(".context-unknown")!;
  expect(unknown.textContent).toBe("—");
  expect(unknown.getAttribute("role")).toBe("img");
  expect(unknown.getAttribute("aria-label")).toBe("Context usage unknown");
  expect(unknown.getAttribute("title")).toBe(reason);
  expect(container.querySelector(".context-trigger")).toBeNull();
});
