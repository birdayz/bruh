// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root as ReactRoot } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi, type MockInstance } from "vitest";
import * as AppModule from "./App";
import Root from "./Root";
import { authenticationExpired } from "./lib/auth";

// Keep the actual App and root routing. Any App mount or chat RPC is a failure,
// including authentication/account reads that could later start a conversation.
const chat = vi.hoisted(() => ({
  getAccount: vi.fn(),
  listConversations: vi.fn(),
  createConversation: vi.fn(),
  watch: vi.fn(),
  send: vi.fn(),
}));
vi.mock("./lib/rpc", async original => ({
  ...await original<typeof import("./lib/rpc")>(),
  client: chat,
}));

const id = "12345678-abcd-4321-9876-123456789abc";
const instance = "fedcba98-7654-3210-abcd-123456789abc";
const otherInstance = "abcdef01-2345-6789-abcd-ef0123456789";
const path = `/widgets/instances/${instance}`;
const input = { kind: "widget", id, title: "Saved totals", data: { count: 7, values: [null, false, "<script>not HTML</script>"] } };
const json = (value: unknown, status = 200) => new Response(JSON.stringify(value), { status });
let root: ReactRoot;
let container: HTMLDivElement;
let fetchWidget: ReturnType<typeof vi.fn<typeof globalThis.fetch>>;
let appMount: MockInstance<typeof AppModule.default>;

beforeEach(() => {
  vi.clearAllMocks();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  sessionStorage.setItem("bruh-chat", "existing-chat");
  localStorage.setItem("bruh-cwd", "/existing/workspace");
  appMount = vi.spyOn(AppModule, "default");
  fetchWidget = vi.fn<typeof globalThis.fetch>(async url => {
    const request = String(url);
    if (request.startsWith("/api/widget-instances/")) return json(input);
    if (request === `/api/widgets/${id}`) return json({ id, title: "Definition title" });
    if (request === "/api/login") return new Response(null, { status: 204 });
    throw new Error(`Unexpected fetch: ${request}`);
  });
  vi.stubGlobal("fetch", fetchWidget);
  window.history.replaceState({}, "", path);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  expect(appMount).not.toHaveBeenCalled();
  for (const call of Object.values(chat)) expect(call).not.toHaveBeenCalled();
  expect(sessionStorage.getItem("bruh-chat")).toBe("existing-chat");
  expect(localStorage.getItem("bruh-cwd")).toBe("/existing/workspace");
  for (const [url, init] of fetchWidget.mock.calls) {
    expect(String(url)).toMatch(/^\/api\/(widget-instances\/[^/]+|widgets\/[^/]+|login)$/);
    expect(init?.method ?? "GET").toBe(String(url) === "/api/login" ? "POST" : "GET");
  }
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

async function render(url = path) {
  window.history.replaceState({}, "", url);
  await act(async () => root.render(<Root />));
}
function frame() { return container.querySelector<HTMLIFrameElement>("iframe")!; }
function button(text: string) {
  return [...container.querySelectorAll<HTMLButtonElement>("button")].find(value => value.textContent === text)!;
}
async function click(text: string) { await act(async () => button(text).click()); }
async function ready(target = frame()) {
  const post = vi.spyOn(target.contentWindow!, "postMessage").mockImplementation(() => {});
  await act(async () => window.dispatchEvent(new MessageEvent("message", { source: target.contentWindow, data: { type: "bruh-widget:ready" } })));
  return post;
}
async function login(key = "fixture-access-key") {
  const field = container.querySelector<HTMLInputElement>("#access-key")!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(field, key);
    field.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => container.querySelector("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true })));
}
const instanceRequests = () => fetchWidget.mock.calls.filter(([url]) => String(url).startsWith("/api/widget-instances/"));

it("selects the preview before mounting App and loads full input before the ordinary sandboxed frame", async () => {
  let finish!: (response: Response) => void;
  fetchWidget.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  await render();
  expect(container.querySelector("h1")?.textContent).toBe("Widget preview");
  expect(frame()).toBeNull();
  expect(fetchWidget).toHaveBeenCalledExactlyOnceWith(`/api/widget-instances/${instance}`, expect.objectContaining({ credentials: "same-origin", signal: expect.any(AbortSignal) }));
  const data = { ...input.data, text: "😀".repeat(4000), nested: { original: true } };
  await act(async () => finish(json({ ...input, title: "<img src=x>", data })));
  expect(frame().getAttribute("src")).toBe(`/api/widgets/${id}/frame`);
  expect(frame().getAttribute("sandbox")).toBe("allow-scripts");
  expect(frame().getAttribute("referrerpolicy")).toBe("no-referrer");
  expect(frame().getAttribute("srcdoc")).toBeNull();
  expect(frame().getAttribute("allow")).toBeNull();
  expect(frame().title).toBe("<img src=x>");
  expect(container.querySelector("img")).toBeNull();
  expect(container.textContent).not.toContain(data.text);
  expect(container.querySelector(".widget-preview-link")).toBeNull();
  const post = vi.spyOn(frame().contentWindow!, "postMessage").mockImplementation(() => {});
  await act(async () => window.dispatchEvent(new MessageEvent("message", { source: window, data: { type: "bruh-widget:ready" } })));
  expect(post).not.toHaveBeenCalled();
  await act(async () => window.dispatchEvent(new MessageEvent("message", { source: frame().contentWindow, data: { type: "bruh-widget:ready" } })));
  expect(post).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data }, "*");
});

it.each([
  "/widgets/instances", "/widgets/instances/", "/widgets/instances/not-a-uuid",
  `/widgets/instances/${instance.toUpperCase()}`, `/widgets/instances/${instance}/frame`,
  `/widgets/instances/%66${instance.slice(1)}`, `/widgets/instances/${instance}%0a`,
])("keeps an invalid preview local without App, login or requests: %s", async url => {
  await render(url);
  expect(container.querySelector('[role="alert"]')?.textContent).toBe("Invalid widget preview link.");
  expect(container.querySelector("form")).toBeNull();
  expect(frame()).toBeNull();
  expect(fetchWidget).not.toHaveBeenCalled();
  await act(async () => authenticationExpired.dispatchEvent(new Event("expired")));
  expect(fetchWidget).not.toHaveBeenCalled();
  expect(container.querySelector("form")).toBeNull();
});

it.each([
  null, {}, { ...input, kind: "other" }, { ...input, kind: undefined },
  { ...input, id: id.toUpperCase() }, { ...input, title: undefined },
  { ...input, title: [] }, { ...input, data: [] }, { ...input, data: undefined },
  { ...input, data: { text: "x".repeat(256 * 1024) } },
])("strictly rejects corrupt full input without loading metadata or a frame: %#", async saved => {
  fetchWidget.mockResolvedValueOnce(json(saved));
  await render();
  expect(container.querySelector('[role="alert"]')?.textContent).toContain("Widget could not be loaded.");
  expect(frame()).toBeNull();
  expect(fetchWidget).toHaveBeenCalledTimes(1);
});

it.each(["missing", "server", "network", "json"])("allows read-only retry after a %s failure", async failure => {
  if (failure === "network") fetchWidget.mockRejectedValueOnce(new TypeError("Network error"));
  else fetchWidget.mockResolvedValueOnce(failure === "json" ? new Response("{") : json({}, failure === "missing" ? 404 : 500));
  await render();
  expect(frame()).toBeNull();
  expect(container.querySelector('[role="alert"]')?.textContent).toContain(failure === "missing" ? "Widget unavailable." : "Widget could not be loaded.");
  await click("Retry");
  expect(frame()).not.toBeNull();
  expect(instanceRequests()).toHaveLength(2);
  expect(await ready()).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data: input.data }, "*");
});

it("keeps the preview URL through normal login, frame reload and page refresh, with original input and no chat effects", async () => {
  fetchWidget.mockResolvedValueOnce(json({}, 401));
  await render();
  expect(container.querySelector(".login-screen")).not.toBeNull();
  expect(frame()).toBeNull();
  expect(window.location.pathname).toBe(path);
  await login("  fixture-access-key  ");
  expect(fetchWidget).toHaveBeenCalledWith("/api/login", expect.objectContaining({
    credentials: "same-origin", method: "POST", headers: { authorization: "Bearer fixture-access-key" },
  }));
  expect(window.location.pathname).toBe(path);
  expect(window.location.search).toBe("");
  expect(window.location.hash).toBe("");
  const initial = frame();
  const oldPost = await ready(initial);
  expect(oldPost).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data: input.data }, "*");
  // Widget-local state has no authority to replace the saved input.
  await act(async () => window.dispatchEvent(new MessageEvent("message", { source: initial.contentWindow, data: { type: "bruh-widget:input", data: { count: 99 } } })));
  await click("Reload");
  expect(frame()).not.toBe(initial);
  expect(instanceRequests()).toHaveLength(2);
  expect(await ready()).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data: input.data }, "*");
  await act(async () => window.dispatchEvent(new MessageEvent("message", { source: initial.contentWindow, data: { type: "bruh-widget:ready" } })));
  expect(oldPost).toHaveBeenCalledTimes(1);
  await act(async () => root.unmount());
  root = createRoot(container);
  await render();
  expect(instanceRequests()).toHaveLength(3);
  expect(await ready()).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data: input.data }, "*");
  expect(window.location.pathname).toBe(path);
});

it("stays on the preview after a failed login and retries the same saved input", async () => {
  fetchWidget.mockResolvedValueOnce(json({}, 401));
  await render();
  fetchWidget.mockResolvedValueOnce(new Response("Access denied.", { status: 401 }));
  await login();
  expect(container.querySelector(".login-error")?.textContent).toBe("Access denied.");
  expect(window.location.pathname).toBe(path);
  expect(instanceRequests()).toHaveLength(1);
  await login();
  expect(frame()).not.toBeNull();
  expect(window.location.pathname).toBe(path);
  expect(instanceRequests()).toHaveLength(2);
});

it("uses normal login when the shared WidgetView discovers expired metadata authentication", async () => {
  fetchWidget.mockImplementationOnce(async () => json(input)).mockResolvedValueOnce(json({}, 401));
  await render();
  expect(container.querySelector(".login-screen")).not.toBeNull();
  expect(frame()).toBeNull();
  await login();
  expect(await ready()).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data: input.data }, "*");
  expect(window.location.pathname).toBe(path);
});

it("aborts pending input on auth expiry and ignores its late response after sign-in", async () => {
  let finish!: (response: Response) => void;
  fetchWidget.mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  await render();
  const signal = fetchWidget.mock.calls[0][1]!.signal!;
  await act(async () => authenticationExpired.dispatchEvent(new Event("expired")));
  expect(signal.aborted).toBe(true);
  expect(container.querySelector(".login-screen")).not.toBeNull();
  await login();
  const currentFrame = frame();
  await act(async () => finish(json({ ...input, title: "Stale title", data: { stale: true } })));
  expect(frame()).toBe(currentFrame);
  expect(container.textContent).not.toContain("Stale title");
  expect(await ready()).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data: input.data }, "*");
});

it("aborts input when the preview route changes and cannot apply stale response bodies", async () => {
  let finish!: (text: string) => void;
  fetchWidget.mockResolvedValueOnce({ ok: true, status: 200, text: () => new Promise(resolve => { finish = resolve; }) } as Response);
  await render();
  const oldSignal = fetchWidget.mock.calls[0][1]!.signal!;
  await render(`/widgets/instances/${otherInstance}`);
  expect(oldSignal.aborted).toBe(true);
  const current = frame();
  await act(async () => finish(JSON.stringify({ ...input, title: "Stale title" })));
  expect(frame()).toBe(current);
  expect(container.textContent).not.toContain("Stale title");
  expect(instanceRequests().map(([url]) => url)).toEqual([`/api/widget-instances/${instance}`, `/api/widget-instances/${otherInstance}`]);
});

it("cleans up requests, auth/message listeners and readiness timers when the preview unmounts", async () => {
  vi.useFakeTimers();
  const removeAuth = vi.spyOn(authenticationExpired, "removeEventListener");
  const removeMessage = vi.spyOn(window, "removeEventListener");
  await render();
  const signals = fetchWidget.mock.calls.map(([, init]) => init!.signal!);
  expect(vi.getTimerCount()).toBeGreaterThan(0);
  await act(async () => root.render(null));
  expect(signals.every(signal => signal.aborted)).toBe(true);
  expect(removeAuth).toHaveBeenCalledWith("expired", expect.any(Function));
  expect(removeMessage).toHaveBeenCalledWith("message", expect.any(Function));
  expect(vi.getTimerCount()).toBe(0);
  const requests = fetchWidget.mock.calls.length;
  await act(async () => authenticationExpired.dispatchEvent(new Event("expired")));
  expect(fetchWidget).toHaveBeenCalledTimes(requests);
  expect(container.textContent).toBe("");
});
