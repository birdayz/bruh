// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const rpc = vi.hoisted(() => ({
  getProviderSetup: vi.fn(),
  saveProviderSetup: vi.fn(),
  prepareProviderSetup: vi.fn(),
  startProviderLogin: vi.fn(),
  submitProviderLogin: vi.fn(),
}));
vi.mock("@/lib/rpc", () => ({ client: rpc, errorMessage: (e: Error) => e.message }));
import { ProviderSetup, unencrypted } from "./provider-setup";

const provider = (type: string, heading: string, more = {}) => ({
  id: { type, name: "default" }, label: type, summary: `about ${type}`, heading,
  ready: false, found: "", problem: `${type}: no key`, takesKey: true, keyUrl: "", keyFound: "", ...more,
});
const KEY = "API key";
const offer = (...providers: object[]) =>
  rpc.getProviderSetup.mockResolvedValue({ providers, credentialsPath: "/h/keys.json", configPath: "/h/config.yaml" });
const saved = { result: { case: "saved", value: { model: "m" } } };
const problem = (message: string) => ({ result: { case: "problem", value: { message } } });

let root: Root;
let container: HTMLDivElement;
const onSaved = vi.fn();
const button = (label: string) =>
  [...container.querySelectorAll("button")].find((b) => b.textContent === label || b.querySelector("strong")?.textContent === label)!;
const click = (label: string) => act(async () => button(label).click());
const type = (field: HTMLInputElement, value: string) => act(async () => {
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(field, value);
  field.dispatchEvent(new Event("input", { bubbles: true }));
});
const field = (kind: string) => container.querySelector<HTMLInputElement>(`input[type="${kind}"]`)!;
const render = () => act(async () => root.render(<ProviderSetup onSaved={onSaved} />));

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  for (const mock of [...Object.values(rpc), onSaved]) mock.mockReset();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

it("groups providers under the host's headings and takes what works with one click", async () => {
  offer(
    provider("gem", "Works", { ready: true, found: "key in GEM_KEY", keyFound: "key in GEM_KEY" }),
    provider("one", KEY), provider("two", KEY),
  );
  rpc.saveProviderSetup.mockResolvedValue(saved);
  await render();
  expect([...container.querySelectorAll("h3")].map((h) => h.textContent)).toEqual(["Works", KEY]);
  expect(button("gem").textContent).toContain("key in GEM_KEY");
  expect(document.activeElement).toBe(button("gem"));
  const enter = (repeat: boolean) => button("gem").dispatchEvent(new KeyboardEvent("keydown", {
    key: "Enter", bubbles: true, cancelable: true, repeat,
  }));
  expect(enter(true)).toBe(false);
  expect(enter(false)).toBe(true);
  expect(rpc.saveProviderSetup).not.toHaveBeenCalled();
  button("gem").dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true }));
  expect(document.activeElement).toBe(button("one"));
  await click("gem");
  expect(rpc.saveProviderSetup.mock.calls[0][0]).toMatchObject({
    provider: { type: "gem", name: "default" }, key: undefined, address: undefined, select: true, unchecked: false,
  });
  expect(onSaved).toHaveBeenCalledWith({ provider: { type: "gem", name: "default" }, summary: "gem" });
});

it("keeps a refused key in its masked field and saves it only when asked again", async () => {
  offer(provider("one", KEY));
  rpc.saveProviderSetup.mockResolvedValueOnce(problem("401: refused")).mockResolvedValue(saved);
  await render();
  await click("one");
  expect(button("Check and save").disabled).toBe(true);
  expect(button("Save anyway")).toBeUndefined();
  await type(field("password"), " sk-1 ");
  await click("Check and save");
  expect(container.querySelector('[role="alert"]')!.textContent).toBe("401: refused");
  expect(field("password").value).toBe(" sk-1 ");
  expect(onSaved).not.toHaveBeenCalled();
  await click("Save anyway");
  expect(rpc.saveProviderSetup.mock.calls.map(([r]) => [r.key, r.unchecked])).toEqual([["sk-1", false], ["sk-1", true]]);
  expect(onSaved).toHaveBeenCalledTimes(1);
});

it("sends an address only when it changed, and then never the key in use", async () => {
  offer(provider("den", "Server", { address: "http://a/v1", keyFound: "stored key" }));
  rpc.saveProviderSetup.mockResolvedValue(problem("no"));
  await render();
  await click("den");
  expect(container.textContent).toContain("/h/config.yaml");
  await click("Check and save");
  await type(field("url"), "http://b/v1");
  expect(button("Save anyway")).toBeUndefined();
  await click("Check and save");
  expect(rpc.saveProviderSetup.mock.calls.map(([r]) => [r.address, r.key])).toEqual([
    [undefined, undefined], ["http://b/v1", undefined],
  ]);
});

it("discloses a configuration-owned key even when the server address takes the row", async () => {
  const fixed = { takesKey: false, keyFound: "key in config.yaml" };
  offer(provider("remote", "Ready", { ...fixed, ready: true, found: "https://example.com/v1" }),
    provider("local", "Server", fixed));
  await render();
  expect(button("remote").textContent).toContain("https://example.com/v1 · key in config.yaml");
  await click("local");
  expect(container.textContent).toContain("key in config.yaml");
  expect(field("password")).toBeNull();
  expect(button("Check again")).toBeDefined();
});

it("asks for a model only when the host requests a choice", async () => {
  offer(provider("one", KEY), provider("two", KEY, { ready: true }));
  rpc.saveProviderSetup
    .mockResolvedValueOnce({ result: { case: "chooseModel", value: { models: ["x", "y"] } } })
    .mockResolvedValue(saved);
  await render();
  await click("two");
  await act(async () => {
    const select = container.querySelector("select")!;
    select.value = "y";
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
  await click("Use this model");
  expect(rpc.saveProviderSetup.mock.calls.map(([r]) => [r.provider.type, r.model, r.select])).toEqual([
    ["two", "", true], ["two", "y", true],
  ]);
});

it("shows a provider's own words where setup has nothing to ask, and looks again", async () => {
  offer(provider("cli", "Other", { takesKey: false, problem: "install the tool" }));
  await render();
  await click("cli");
  expect(container.textContent).toContain("install the tool");
  await click("Check again");
  expect(rpc.getProviderSetup).toHaveBeenCalledTimes(2);
});

it("shows a pending server move as restart-only, not a keyless save", async () => {
  const problem = "Server address changed. Restart this host to use the new settings.";
  offer(provider("den", "Local or custom server", { takesKey: false, problem }));
  await render();
  await click("den");
  expect(container.textContent).toContain(problem);
  expect(container.querySelector("form")).toBeNull();
  await click("Check again");
  expect(rpc.getProviderSetup).toHaveBeenCalledTimes(2);
  expect(rpc.saveProviderSetup).not.toHaveBeenCalled();
  expect(rpc.prepareProviderSetup).not.toHaveBeenCalled();
});

it("stops a check when it closes", async () => {
  offer(provider("one", KEY, { ready: true }));
  rpc.saveProviderSetup.mockReturnValue(new Promise(() => {}));
  await render();
  await click("one");
  const { signal } = rpc.saveProviderSetup.mock.calls[0][1];
  expect(signal.aborted).toBe(false);
  await act(async () => root.render(null));
  expect(signal.aborted).toBe(true);
});

it("asks before installation, retries a failure and waits for manual requirements", async () => {
  offer(provider("tool", "Subscription", { takesKey: false, requirements: true }));
  const runtime = { text: "Runtime 20", met: true };
  const sdk = { text: "SDK", action: "Download from npm", installable: true };
  const manual = { text: "Not signed in", action: "Run tool login" };
  const results = [[runtime, sdk], [runtime, { ...sdk, error: "Offline" }], [runtime, manual], [runtime]];
  rpc.prepareProviderSetup.mockImplementation(async function* () {
    yield { progress: "Checking…" };
    yield { requirements: results.shift() };
  });
  rpc.saveProviderSetup.mockResolvedValue(saved);
  await render();
  expect(rpc.prepareProviderSetup).not.toHaveBeenCalled();
  await click("tool");
  expect(container.textContent).toContain("Download from npm");
  expect(document.activeElement).toBe(button("Install"));
  await click("Install");
  expect(container.textContent).toContain("Offline");
  await click("Install");
  expect(container.textContent).toContain("Run tool login");
  expect(button("Install")).toBeUndefined();
  expect(rpc.saveProviderSetup).not.toHaveBeenCalled();
  await click("Check again");
  expect(rpc.prepareProviderSetup.mock.calls.map(([r]) => r.install)).toEqual([false, true, true, false]);
  expect(onSaved).toHaveBeenCalledWith({ provider: { type: "tool", name: "default" }, summary: "tool" });
});

it("cancels a streaming check on returning to the list", async () => {
  offer(provider("tool", "Subscription", { takesKey: false, requirements: true }));
  rpc.prepareProviderSetup.mockImplementation(async function* () {
    yield { progress: "Looking for runtime" };
    await new Promise(() => {});
  });
  await render();
  await click("tool");
  expect(container.textContent).toContain("Looking for runtime");
  await click(" All providers");
  expect(rpc.prepareProviderSetup.mock.calls[0][1].signal.aborted).toBe(true);
  expect(rpc.saveProviderSetup).not.toHaveBeenCalled();
});

it("can choose a model after sign-in without signing in twice", async () => {
  offer(provider("plan", "Subscription", { takesKey: false, interactiveLogin: true }));
  rpc.startProviderLogin.mockImplementation(async function* () { yield { update: { case: "completed" } }; });
  rpc.saveProviderSetup.mockResolvedValueOnce({ result: { case: "chooseModel", value: { models: ["a", "b"] } } })
    .mockResolvedValue(saved);
  await render();
  await click("plan");
  await click("Sign in");
  await click("Use this model");
  expect(rpc.startProviderLogin).toHaveBeenCalledTimes(1);
  expect(onSaved).toHaveBeenCalledTimes(1);
});

it("warns where others could read a key along the way", () => {
  const at = (url: string) => unencrypted(new URL(url) as unknown as Location);
  for (const url of ["http://192.168.1.5:7777", "http://box:7777", "http://100.20.0.1", "http://127.example.com", "http://100.65.example.com"]) expect(at(url)).toBe(true);
  for (const url of ["https://box", "http://localhost:1", "http://127.0.0.1:1", "http://[::1]:1", "http://100.64.0.10:7777", "http://box.example.ts.net"])
    expect(at(url)).toBe(false);
});
