// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { DiagnosticMessage } from "./diagnostic-message";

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

it.each(["\n", "\r\n"])("keeps a large diagnostic exact with %j line endings and a collapsed disclosure", async (newline) => {
  const summary = "Request failed: response stream ended early";
  const message = [summary, "", ...Array.from({ length: 300 }, (_, i) => `  event ${i}: <payload> \"${"x".repeat(500)}\"`), ""].join(newline);
  await act(async () => root.render(<DiagnosticMessage message={message} />));

  expect(container.querySelector(".diagnostic-summary")?.textContent).toBe(summary);
  const details = container.querySelector("details")!;
  const toggle = details.querySelector("summary")!;
  const full = details.querySelector("pre")!;
  expect(toggle.textContent).toBe("Details");
  expect(details.open).toBe(false);
  expect(full.textContent).toBe(message);
  expect(full.getAttribute("aria-label")).toBe("Full details");
  expect(full.tabIndex).toBe(0);

  await act(async () => toggle.click());
  expect(details.open).toBe(true);
  full.focus();
  expect(document.activeElement).toBe(full);
  expect(full.textContent).toBe(message);
  expect(full.querySelector("payload")).toBeNull();

  await act(async () => toggle.click());
  expect(details.open).toBe(false);
  await act(async () => toggle.click());
  await act(async () => root.render(<DiagnosticMessage message={`${summary}\n\nNew details`} />));
  expect(container.querySelector("details")?.open).toBe(false);
});

it("shows a short error directly without an unnecessary disclosure", async () => {
  await act(async () => root.render(<DiagnosticMessage message="Connection lost" />));
  expect(container.textContent).toBe("Connection lost");
  expect(container.querySelector("details")).toBeNull();
});

it("bounds a single-line summary without discarding any of its diagnostic", async () => {
  const message = `Request failed: ${"unbroken".repeat(1000)}`;
  await act(async () => root.render(<DiagnosticMessage message={message} prefix="Last turn failed: " />));
  expect(container.querySelector(".diagnostic-summary")?.textContent).toBe(`Last turn failed: ${message.slice(0, 200)}…`);
  expect(container.querySelector("details")?.open).toBe(false);
  expect(container.querySelector("pre")?.textContent).toBe(message);
});
