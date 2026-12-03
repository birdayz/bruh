// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { authenticationExpired } from "@/lib/auth";
import type { Block, CodeExecution } from "@/lib/chat";
import { TranscriptBlock } from "./transcript";

vi.mock("./chart-view", () => ({ default: () => <div data-chart>Plotted chart</div> }));

const id = "12345678-abcd-4321-9876-123456789abc";
const otherId = "abcdef01-2345-6789-abcd-ef0123456789";
const instance = "fedcba98-7654-3210-abcd-123456789abc";
const reference = { kind: "widget", id, title: "Totals", instance };
const input = { kind: "widget", id, title: "Saved totals", data: { count: 7 } };
const json = (value: unknown, status = 200) => new Response(JSON.stringify(value), { status });
const fence = (data: Record<string, unknown> = { count: 7 }, fields: Record<string, unknown> = {}) =>
  `\`\`\`widget\n${JSON.stringify({ id, data, ...fields })}\n\`\`\``;
const tool = (fields: Partial<Block> = {}): Block => ({ key: 1, kind: "tool", name: "widgets", text: "", args: '{"action":"render"}', output: JSON.stringify(reference), ...fields });
const presentation = (fields: Partial<CodeExecution> = {}): CodeExecution => ({
  kind: "code_execution", language: "typescript", source: "await tools.widgets({action: 'render'});", logs: [], error: null,
  calls: [{ name: "widgets", arguments: "{}", result: JSON.stringify(reference), is_error: false }], ...fields,
});

let root: Root;
let container: HTMLDivElement;
let fetchWidget: ReturnType<typeof vi.fn<typeof globalThis.fetch>>;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  fetchWidget = vi.fn<typeof globalThis.fetch>(async url => {
    const path = String(url);
    if (path.startsWith("/api/widget-instances/")) return json(input);
    if (/^\/api\/widgets\/[^/]+$/.test(path)) return json({ id: path.split("/").at(-1), title: "Saved totals" });
    throw new Error(`Unexpected fetch: ${path}`);
  });
  vi.stubGlobal("fetch", fetchWidget);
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

async function render(...blocks: Block[]) {
  await act(async () => root.render(<>{blocks.map(block => <TranscriptBlock key={block.key} block={block} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />)}</>));
}
async function markdown(text: string, streaming = false) {
  await render({ key: 1, kind: "assistant", text, streaming });
}
async function message(source: Window | null, data: unknown) {
  await act(async () => { window.dispatchEvent(new MessageEvent("message", { source, data })); });
}
async function retry() {
  await act(async () => container.querySelector<HTMLButtonElement>(".widget-error button")!.click());
}
function frame() { return container.querySelector<HTMLIFrameElement>(".widget-block iframe")!; }
function interceptInput(target = frame()) {
  return vi.spyOn(target.contentWindow!, "postMessage").mockImplementation(() => {});
}

it("validates metadata before mounting an allow-scripts-only frame and keeps surrounding Markdown", async () => {
  let finish!: (value: Response) => void;
  fetchWidget.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  await markdown(`Before.\n\n${fence()}\n\nAfter.`);
  expect(frame()).toBeNull();
  expect(container.querySelector('[role="status"]')?.textContent).toBe("Loading widget…");
  expect(fetchWidget).toHaveBeenCalledWith(`/api/widgets/${id}`, expect.objectContaining({ credentials: "same-origin", signal: expect.any(AbortSignal) }));
  await act(async () => finish(json({ id, title: "Saved totals" })));
  expect(frame().getAttribute("src")).toBe(`/api/widgets/${id}/frame`);
  expect(frame().getAttribute("sandbox")).toBe("allow-scripts");
  expect(frame().getAttribute("referrerpolicy")).toBe("no-referrer");
  expect(frame().getAttribute("srcdoc")).toBeNull();
  expect(frame().getAttribute("allow")).toBeNull();
  expect(frame().title).toBe("Saved totals");
  expect(container.textContent).toContain("Before.");
  expect(container.textContent).toContain("After.");
});

it("waits for the streaming fence to close, then reuses the same frame in completed history", async () => {
  await markdown('```widget\n{"id":', true);
  expect(container.querySelector('[role="alert"]')).toBeNull();
  expect(fetchWidget).not.toHaveBeenCalled();
  await markdown(fence().slice(0, -4), true);
  expect(frame()).toBeNull();
  expect(fetchWidget).not.toHaveBeenCalled();
  await markdown(fence(), true);
  const initial = frame();
  expect(initial).not.toBeNull();
  await markdown(fence());
  expect(frame()).toBe(initial);
  expect(fetchWidget).toHaveBeenCalledTimes(1);
});

it("uses the Markdown parser for tilde fences, CRLF and list nesting alongside charts", async () => {
  await markdown(`- Totals\r\n\r\n  ~~~widget\r\n  ${JSON.stringify({ id, data: {} })}\r\n  ~~~\r\n\r\n\`\`\`chart\n{"type":"line","data":{"datasets":[{"data":[1]}]}}\n\`\`\``);
  await act(async () => new Promise(resolve => setTimeout(resolve, 0)));
  expect(container.querySelector("li .widget-block iframe")).not.toBeNull();
  expect(container.querySelector("[data-chart]")).not.toBeNull();
});

it("does not interpret human text, ordinary code, or examples inside a longer fence", async () => {
  await render({ key: 1, kind: "user", text: fence() });
  expect(container.querySelector(".widget-block")).toBeNull();
  await markdown(`Inline \`widget\`.\n\n\`\`\`json\n${JSON.stringify({ id, data: {} })}\n\`\`\`\n\n\`\`\`\`markdown\n${fence()}\n\`\`\`\``);
  expect(container.querySelector(".widget-block")).toBeNull();
  expect(container.textContent).toContain("```widget");
  expect(fetchWidget).not.toHaveBeenCalled();
});

it.each(['```widget\n{"id":', '```widget\nnot JSON <img src="https://example.com/leak">\n```', fence({}, { id: `${id}/frame` }), fence({}, { data: [] })])("keeps malformed completed widgets local without fetching or inserting HTML", async text => {
  await markdown(text);
  expect(container.querySelector('[role="alert"]')?.textContent).toContain("Widget could not be rendered.");
  expect(container.querySelector('[role="status"]')).toBeNull();
  expect(container.querySelector("img")).toBeNull();
  expect(frame()).toBeNull();
  expect(fetchWidget).not.toHaveBeenCalled();
});

it("sends input only after readiness from its own frame, then updates data without reloading", async () => {
  await markdown(fence({ count: 7 }, { title: "<img src=x>" }));
  const initial = frame();
  const post = interceptInput();
  expect(post).not.toHaveBeenCalled();
  expect(initial.title).toBe("<img src=x>");
  expect(container.querySelector("img")).toBeNull();
  await message(window, { type: "bruh-widget:ready" });
  await message(null, { type: "bruh-widget:ready" });
  await message(initial.contentWindow, { type: "unknown", data: {} });
  expect(post).not.toHaveBeenCalled();
  expect(initial.getAttribute("aria-busy")).toBe("true");
  await message(initial.contentWindow, { type: "bruh-widget:ready" });
  expect(post).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data: { count: 7 } }, "*");
  expect(initial.getAttribute("aria-busy")).toBe("false");
  expect(container.querySelector('[role="status"]')).toBeNull();
  await markdown(fence({ count: 9 }));
  expect(frame()).toBe(initial);
  expect(fetchWidget).toHaveBeenCalledTimes(1);
  expect(post).toHaveBeenLastCalledWith({ type: "bruh-widget:input", data: { count: 9 } }, "*");
  expect(post).toHaveBeenCalledTimes(2);
  await markdown(`Updated.\n\n${fence({ count: 9 })}`);
  expect(post).toHaveBeenCalledTimes(2);
});

it("validates resize sources and finite numeric heights, clamping to 120–1600 pixels", async () => {
  await markdown(fence());
  await message(window, { type: "bruh-widget:resize", height: 900 });
  expect(frame().style.height).toBe("240px");
  for (const height of [NaN, Infinity, -Infinity, "900", null, {}]) {
    await message(frame().contentWindow, { type: "bruh-widget:resize", height });
    expect(frame().style.height).toBe("240px");
  }
  for (const [height, expected] of [[-10, 120], [99999, 1600], [450.5, 450.5]]) {
    await message(frame().contentWindow, { type: "bruh-widget:resize", height });
    expect(frame().style.height).toBe(`${expected}px`);
  }
});

it("keeps two instances of the same definition separate", async () => {
  await markdown(`${fence({ count: 1 })}\n\n${fence({ count: 2 })}`);
  const frames = [...container.querySelectorAll<HTMLIFrameElement>("iframe")];
  expect(frames).toHaveLength(2);
  const posts = frames.map(interceptInput);
  await message(frames[0].contentWindow, { type: "bruh-widget:ready" });
  expect(posts[0]).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data: { count: 1 } }, "*");
  expect(posts[1]).not.toHaveBeenCalled();
  await message(frames[1].contentWindow, { type: "bruh-widget:ready" });
  expect(posts[1]).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data: { count: 2 } }, "*");
});

it.each([404, 500])("shows a recoverable metadata error for HTTP %s", async status => {
  fetchWidget.mockResolvedValueOnce(json({}, status));
  await markdown(fence());
  expect(frame()).toBeNull();
  expect(container.querySelector('[role="alert"]')?.textContent).toContain(status === 404 ? "Widget unavailable." : "Widget could not be loaded.");
  await retry();
  expect(fetchWidget).toHaveBeenCalledTimes(2);
  expect(frame()).not.toBeNull();
});

it("reports authentication expiry and offers retry after a failed request", async () => {
  const expired = vi.fn();
  authenticationExpired.addEventListener("expired", expired);
  try {
    fetchWidget.mockResolvedValueOnce(json({}, 401));
    await markdown(fence());
    expect(expired).toHaveBeenCalledOnce();
    expect(frame()).toBeNull();
    fetchWidget.mockRejectedValueOnce(new TypeError("Network error"));
    await retry();
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("Widget could not be loaded.");
    await retry();
    expect(frame()).not.toBeNull();
  } finally { authenticationExpired.removeEventListener("expired", expired); }
});

it.each([{ id: otherId, title: "Wrong" }, { id, title: null }, null])("rejects mismatched or malformed metadata %j", async metadata => {
  fetchWidget.mockResolvedValueOnce(json(metadata));
  await markdown(fence());
  expect(frame()).toBeNull();
  expect(container.querySelector('[role="alert"]')?.textContent).toContain("Widget could not be loaded.");
});

it("retries a failed frame through metadata and creates a fresh sandbox", async () => {
  await markdown(fence());
  const initial = frame();
  await act(async () => initial.dispatchEvent(new Event("error")));
  expect(frame()).toBeNull();
  expect(container.querySelector('[role="alert"]')?.textContent).toContain("Widget could not be loaded.");
  await retry();
  expect(frame()).not.toBe(initial);
  expect(frame().getAttribute("sandbox")).toBe("allow-scripts");
  expect(fetchWidget).toHaveBeenCalledTimes(2);
});

it.each([false, true])("times out an unresponsive frame, but not a ready frame (ready=%s)", async ready => {
  vi.useFakeTimers();
  await markdown(fence());
  if (ready) {
    interceptInput();
    await message(frame().contentWindow, { type: "bruh-widget:ready" });
  }
  await act(async () => { vi.advanceTimersByTime(15000); });
  if (ready) {
    expect(frame()).not.toBeNull();
    expect(container.querySelector('[role="alert"]')).toBeNull();
  } else {
    expect(frame()).toBeNull();
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("Widget did not respond.");
    await retry();
    expect(frame()).not.toBeNull();
  }
});

it("aborts pending metadata on replacement and ignores a stale response", async () => {
  let finish!: (value: Response) => void;
  let signal!: AbortSignal;
  fetchWidget.mockImplementationOnce((_url, init) => {
    signal = init!.signal!;
    return new Promise(resolve => { finish = resolve; });
  });
  await markdown(fence());
  expect(signal.aborted).toBe(false);
  await markdown(fence({}, { id: otherId }));
  expect(signal.aborted).toBe(true);
  expect(frame().getAttribute("src")).toBe(`/api/widgets/${otherId}/frame`);
  await act(async () => finish(json({ id, title: "Stale" })));
  expect(frame().getAttribute("src")).toBe(`/api/widgets/${otherId}/frame`);
  expect(container.textContent).not.toContain("Stale");
  const activeSignal = fetchWidget.mock.calls[1][1]!.signal!;
  await render();
  expect(activeSignal.aborted).toBe(true);
});

it("cleans up the frame's message listener and readiness timer on unmount", async () => {
  vi.useFakeTimers();
  const remove = vi.spyOn(window, "removeEventListener");
  await markdown(fence());
  expect(vi.getTimerCount()).toBeGreaterThan(0);
  await render();
  expect(remove).toHaveBeenCalledWith("message", expect.any(Function));
  expect(vi.getTimerCount()).toBe(0);
});

it("loads a successful direct tool instance outside collapsed details and fetches its full input", async () => {
  const data = { text: "x".repeat(8000) };
  fetchWidget.mockImplementation(async url => String(url).includes("widget-instances") ? json({ ...input, data }) : json({ id, title: "Saved totals" }));
  await render(tool());
  expect(container.querySelector(".tool-heading")?.getAttribute("data-state")).toBe("closed");
  expect(frame().closest(".tool-card")).toBeNull();
  expect(container.querySelectorAll(".tool-widgets iframe")).toHaveLength(1);
  expect(fetchWidget).toHaveBeenCalledWith(`/api/widget-instances/${instance}`, expect.objectContaining({ credentials: "same-origin", signal: expect.any(AbortSignal) }));
  const post = interceptInput();
  await message(frame().contentWindow, { type: "bruh-widget:ready" });
  expect(post).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data }, "*");
  // Replay resolves the durable input again rather than relying on browser-local state.
  await render();
  await render(tool());
  const replayPost = interceptInput();
  await message(frame().contentWindow, { type: "bruh-widget:ready" });
  expect(replayPost).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data }, "*");
});

it.each([
  { ...input, id: otherId },
  { ...input, kind: "other" },
  { ...input, data: [] },
  { ...input, data: { text: "x".repeat(256 * 1024) } },
])("does not run invalid or mismatched saved instance input", async saved => {
  fetchWidget.mockImplementation(async url => String(url).includes("widget-instances") ? json(saved) : json({ id, title: "Saved totals" }));
  await render(tool());
  expect(frame()).toBeNull();
  expect(container.querySelector('[role="alert"]')?.textContent).toContain("Widget could not be loaded.");
});

it("handles a missing saved instance with retry", async () => {
  fetchWidget.mockImplementationOnce(async () => json({ id, title: "Saved totals" })).mockResolvedValueOnce(json({}, 404));
  await render(tool());
  expect(frame()).toBeNull();
  expect(container.querySelector('[role="alert"]')?.textContent).toContain("Widget unavailable.");
  await retry();
  expect(frame()).not.toBeNull();
});

it("links durable instances to a canonical local preview, ignoring tool-supplied URLs", async () => {
  await render(tool({ output: JSON.stringify({
    ...reference, title: "<img src=x>", preview_path: "//example.com/private", preview_url: "javascript:alert(1)",
  }) }));
  const link = container.querySelector<HTMLAnchorElement>(".widget-preview-link")!;
  expect(link.textContent).toBe("Open preview");
  expect(link.getAttribute("href")).toBe(`/widgets/instances/${instance}`);
  expect(link.target).toBe("_blank");
  expect(link.rel).toBe("noopener noreferrer");
  expect(container.querySelector("img")).toBeNull();
  await markdown(fence());
  expect(container.querySelector(".widget-preview-link")).toBeNull();
});

it("renders recorded nested widget calls without requiring a returned value", async () => {
  await render(tool({ name: "script", output: "done", presentation: presentation() }));
  expect(container.querySelectorAll(".tool-widgets iframe")).toHaveLength(1);
  expect(frame().closest(".tool-card")).toBeNull();
});

it("uses successful recorded calls only, never duplicate script values, logs or legacy output", async () => {
  const recorded = presentation({ value: reference, logs: [JSON.stringify(reference)] });
  recorded.calls.push(
    { name: "widgets", arguments: "{}", result: JSON.stringify(reference), is_error: true },
    { name: "read", arguments: "{}", result: JSON.stringify(reference), is_error: false },
  );
  const legacy = { result: { value: reference, logs: [] }, error: null, trace: [{ id: "1", name: "widgets", arguments: "{}", result: { text: JSON.stringify(reference), is_error: false } }] };
  await render(tool({ name: "script", presentation: recorded, output: JSON.stringify(legacy) }));
  expect(container.querySelectorAll(".widget-block iframe")).toHaveLength(1);
  expect(fetchWidget).toHaveBeenCalledTimes(2);
});

it("supports legacy script traces without promoting their return values", async () => {
  const legacy = { result: { value: reference, logs: [] }, error: null, trace: [{ id: "1", name: "widgets", arguments: "{}", result: { text: JSON.stringify(reference), is_error: false } }] };
  await render(tool({ name: "script", output: JSON.stringify(legacy) }));
  expect(container.querySelectorAll(".widget-block iframe")).toHaveLength(1);
  await render(tool({ name: "script", presentation: presentation({ calls: [] }), output: JSON.stringify(legacy) }));
  expect(container.querySelector(".widget-block")).toBeNull();
});

it("renders a task's recorded widget result even when its successful call precedes a script error", async () => {
  await render(tool({ name: "tasks", isError: true, presentation: presentation({ error: "Later call failed" }) }));
  expect(container.querySelectorAll(".widget-block iframe")).toHaveLength(1);
});

it.each([
  tool({ isError: true }),
  tool({ name: "read" }),
  tool({ output: JSON.stringify({ ...reference, instance: "../bad" }) }),
  tool({ output: JSON.stringify({ id, data: {} }) }),
  tool({ name: "script", presentation: presentation({ calls: [], value: reference }) }),
  tool({ name: "script", presentation: presentation({ calls: [{ name: "widgets", arguments: "{}", result: JSON.stringify(reference), is_error: true }] }) }),
])("does not promote failed, unrelated or untagged tool output", async block => {
  await render(block);
  expect(container.querySelector(".widget-block")).toBeNull();
  expect(fetchWidget).not.toHaveBeenCalled();
});
