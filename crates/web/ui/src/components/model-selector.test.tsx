// @vitest-environment jsdom
import { act, type PropsWithChildren, type HTMLAttributes } from "react";

type FocusHooks = {
  onOpenAutoFocus: (e: Event) => void;
  onInteractOutside: (e: Event) => void;
  onCloseAutoFocus: (e: Event) => void;
};
let focusHooks: FocusHooks;

// Exercise our picker, not Radix's portal/focus geometry (jsdom has no layout).
vi.mock("radix-ui", async (original) => {
  const actual = await original<typeof import("radix-ui")>();
  const { createContext, useContext } = await import("react");
  const Choices = createContext<{ value: string; disabled?: boolean; onValueChange: (value: string) => void }>({ value: "", onValueChange: () => {} });
  const Box = ({ children }: PropsWithChildren) => <div>{children}</div>;
  return { ...actual, RadioGroup: {
    Root: ({ children, value, disabled, onValueChange, className }: PropsWithChildren<{ value: string; disabled?: boolean; onValueChange: (value: string) => void; className?: string }>) => <Choices.Provider value={{ value, disabled, onValueChange }}><div className={className}>{children}</div></Choices.Provider>,
    Item: ({ children, value, className }: PropsWithChildren<{ value: string; className?: string }>) => {
      const choices = useContext(Choices);
      return <button className={className} disabled={choices.disabled} data-state={choices.value === value ? "checked" : "unchecked"} onClick={() => choices.onValueChange(value)}>{children}</button>;
    },
    Indicator: () => null,
  }, Popover: {
    Root: ({ children, open }: PropsWithChildren<{ open: boolean }>) => <div data-open={open}>{children}</div>,
    Trigger: Box,
    Anchor: () => null,
    Portal: Box,
    Content: (props: PropsWithChildren<HTMLAttributes<HTMLDivElement> & FocusHooks & { ref: React.Ref<HTMLDivElement> }>) => {
      focusHooks = props;
      return <div ref={props.ref} className={props.className} tabIndex={-1}>{props.children}</div>;
    },
    Close: ({ children, ...props }: PropsWithChildren<HTMLAttributes<HTMLButtonElement>>) => <button {...props}>{children}</button>,
  } };
});
import { createRoot, type Root } from "react-dom/client";
import { create } from "@bufbuild/protobuf";
import { beforeEach, afterEach, expect, it, vi } from "vitest";
import { ScriptedQuota, failedFacts } from "./provider-quota.fixtures";

vi.mock("@/lib/rpc", () => ({
  errorMessage: (error: unknown) => String(error),
  client: {
    listProviders: vi.fn(),
    startProviderLogin: vi.fn(),
    getModelInfo: vi.fn(),
    getProviderQuota: vi.fn(),
  },
}));
import { client } from "@/lib/rpc";
import { ModelSelector, providerLogo } from "./model-selector";
import { providerKey, type ProviderId } from "@/lib/provider";
import { GetModelInfoResponseSchema, ListProvidersResponseSchema, ProviderIdentitySchema, StartProviderLoginResponseSchema, type GetModelInfoResponse } from "@/gen/bruh/web/v1/web_pb";

const firstProvider = { type: "customfutureprovider", name: "first" };
const secondProvider = { type: "customfutureprovider", name: "second" };

let root: Root;
let el: HTMLDivElement;
let rpc: ScriptedQuota;
beforeEach(() => {
  vi.clearAllMocks();
  vi.mocked(client.listProviders).mockReset().mockResolvedValue(create(ListProvidersResponseSchema, { providers: [
    { id: firstProvider, available: true },
    { id: secondProvider, available: true },
  ] }));
  vi.mocked(client.getModelInfo).mockReset().mockResolvedValue(create(GetModelInfoResponseSchema, {
    defaultModel: "model-a", models: ["model-a", "model-b"], contextWindow: 10000n, efforts: ["low", "high"],
  }));
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} disconnect() {} });
  Element.prototype.scrollIntoView = vi.fn();
  rpc = new ScriptedQuota();
  vi.mocked(client.getProviderQuota).mockImplementation(async (request, options) => ({
    $typeName: "bruh.web.v1.GetProviderQuotaResponse", report: await rpc.read(create(ProviderIdentitySchema, request.provider), !!request.refresh, options!.signal!),
  }));
  el = document.createElement("div");
  document.body.append(el);
  root = createRoot(el);
});
afterEach(async () => {
  await act(async () => root.unmount());
  el.remove();
  vi.unstubAllGlobals();
});
function button(label: string): HTMLButtonElement {
  const found = [...document.querySelectorAll<HTMLButtonElement>("button")].find(b => b.textContent?.trim() === label);
  if (!found) throw new Error(`Missing button ${label}`);
  return found;
}
/** A provider's group in the list. */
const group = (provider: ProviderId) => el.querySelector<HTMLElement>(`[data-provider='${providerKey(provider)}']`)!;
/** A model's row in a provider's group. */
function row(provider: ProviderId, model: string): HTMLElement {
  const found = [...group(provider).querySelectorAll<HTMLElement>(".model-option")].find(r => r.textContent === model);
  if (!found) throw new Error(`Missing ${model} under ${providerKey(provider)}`);
  return found;
}
const models = (provider: ProviderId) => [...group(provider).querySelectorAll(".model-option")].map(r => r.textContent);
const choose = (provider: ProviderId, model: string) => act(async () => row(provider, model).click());
const checked = () => [...el.querySelectorAll<HTMLElement>(".model-option[data-checked]")].map(r => [r.closest("[data-provider]")!.getAttribute("data-provider"), r.textContent]);
const picker = (props: Partial<Parameters<typeof ModelSelector>[0]> = {}) => (
  <ModelSelector provider={{ ...firstProvider }} model="model-a" effort={null} open onOpenChange={() => {}}
    disabled={false} canCompact onCompact={() => {}} onApply={() => {}} {...props} />
);
const lists = () => vi.mocked(client.getModelInfo).mock.calls.filter(([request]) => !request.model).map(([request]) => request.provider);
const details = () => vi.mocked(client.getModelInfo).mock.calls.filter(([request]) => request.model).map(([request]) => [request.provider, request.model]);

it.each([true, false])("focuses search only for fine pointers (%s) and restores the opener unless dismissed outside", async fine => {
  vi.stubGlobal("matchMedia", (query: string) => ({ matches: fine && query === "(pointer: fine)" }));
  await act(async () => root.render(picker()));
  // The composer's effort button is not the picker's own trigger.
  const opener = el.appendChild(document.createElement("button"));
  const other = el.appendChild(document.createElement("button"));
  opener.focus();
  const open = new Event("openAutoFocus", { cancelable: true });
  focusHooks.onOpenAutoFocus(open);
  expect(open.defaultPrevented).toBe(true);
  expect(document.activeElement).toBe(el.querySelector(fine ? '[aria-label="Search models"]' : ".model-selector"));
  const close = new Event("closeAutoFocus", { cancelable: true });
  focusHooks.onCloseAutoFocus(close);
  expect(close.defaultPrevented).toBe(true);
  expect(document.activeElement).toBe(opener);

  focusHooks.onOpenAutoFocus(open);
  focusHooks.onInteractOutside(new Event("pointerDownOutside", { cancelable: true }));
  other.focus();
  focusHooks.onCloseAutoFocus(new Event("closeAutoFocus", { cancelable: true }));
  expect(document.activeElement).toBe(other);
});

it("grows from its anchor, and leaves a press on it to the anchor's own button", async () => {
  const anchor = document.createElement("button");
  document.body.append(anchor);
  const ref = { current: anchor };
  await act(async () => root.render(picker({ anchor: ref })));
  // A press on the model button is not a dismissal it would then reopen.
  const press = new Event("pointerDownOutside", { cancelable: true });
  Object.defineProperty(press, "target", { value: anchor });
  focusHooks.onInteractOutside(press);
  expect(press.defaultPrevented).toBe(true);
  const elsewhere = new Event("pointerDownOutside", { cancelable: true });
  Object.defineProperty(elsewhere, "target", { value: document.body });
  focusHooks.onInteractOutside(elsewhere);
  expect(elsewhere.defaultPrevented).toBe(false);
  anchor.remove();
});

it("lists every available instance's models, grouped, and loads nothing while closed", async () => {
  await act(async () => root.render(picker({ open: false })));
  expect(client.listProviders).not.toHaveBeenCalled();
  expect(client.getModelInfo).not.toHaveBeenCalled();
  await act(async () => root.render(picker()));
  expect(lists()).toEqual([expect.objectContaining(firstProvider), expect.objectContaining(secondProvider)]);
  expect(details()).toEqual([[expect.objectContaining(firstProvider), "model-a"]]);
  expect(models(firstProvider)).toEqual(["model-a", "model-b"]);
  expect(models(secondProvider)).toEqual(["model-a", "model-b"]);
  expect(checked()).toEqual([[providerKey(firstProvider), "model-a"]]);
  expect(el.querySelector(".model-effort")?.textContent).toContain("10K context");
});

it("keeps quota outside catalog validity and performs no quota reads on startup, picker-open, model, effort or redraw", async () => {
  const apply = vi.fn();
  await act(async () => root.render(picker({ open: false, onApply: apply })));
  expect(client.getProviderQuota).not.toHaveBeenCalled();
  await act(async () => root.render(picker({ onApply: apply })));
  expect(client.listProviders).toHaveBeenCalledTimes(1);
  expect(client.getProviderQuota).not.toHaveBeenCalled();
  const [listed, detailed] = [lists().length, details().length];
  await choose(firstProvider, "model-b");
  await act(async () => button("high").click());
  await act(async () => root.render(picker({ onApply: apply })));
  expect(checked()).toEqual([[providerKey(firstProvider), "model-b"]]);
  // A redraw reads no catalog again: only the newly chosen model's details.
  expect(client.listProviders).toHaveBeenCalledTimes(1);
  expect(lists()).toHaveLength(listed);
  expect(details()).toHaveLength(detailed + 1);
  expect(button("high").dataset.state).toBe("checked");
  expect(client.getProviderQuota).not.toHaveBeenCalled();
  expect(button("Use model").disabled).toBe(false);
  await act(async () => button("Subscription quotaView").click());
  expect(client.getProviderQuota).toHaveBeenCalledTimes(1);
  expect(button("Use model").disabled).toBe(false); // Held RPC cannot block the picker.
  await choose(firstProvider, "model-a");
  await act(async () => button("low").click());
  expect(client.getProviderQuota).toHaveBeenCalledTimes(1);
  await act(async () => rpc.calls[0].resolve(failedFacts()));
  expect(button("Use model").disabled).toBe(false);
  await act(async () => button("Use model").click());
  expect(apply).toHaveBeenCalledWith({ provider: expect.objectContaining(firstProvider), model: "model-a", effort: "low" });
  expect(document.body.textContent).toContain("timed out");
  await act(async () => button("Refresh quota").click());
  expect(client.getProviderQuota).toHaveBeenCalledTimes(2);
  // Choosing another instance's model reads that instance's quota.
  await choose(secondProvider, "model-b");
  expect(rpc.calls[1].signal.aborted).toBe(true);
  expect(client.getProviderQuota).toHaveBeenCalledTimes(3);
  expect(rpc.calls[2].provider).toMatchObject(secondProvider);
  await act(async () => root.render(picker({ open: false, onApply: apply })));
  expect(rpc.calls[2].signal.aborted).toBe(true);
  expect(client.listProviders).toHaveBeenCalledTimes(1);
});

it("offers login for an unavailable configured instance and reloads its catalog without applying a selection", async () => {
  vi.mocked(client.listProviders).mockResolvedValueOnce(create(ListProvidersResponseSchema, { providers: [
    { id: firstProvider, available: true },
    { id: secondProvider, interactiveLogin: true, loginNotice: "Provider guidance" },
  ] }));
  vi.mocked(client.startProviderLogin).mockImplementation(async function* () {
    yield create(StartProviderLoginResponseSchema, { update: { case: "completed", value: {} } });
  });
  const apply = vi.fn();
  await act(async () => root.render(picker({ onApply: apply })));
  expect(group(secondProvider).textContent).toContain("sign-in required");
  expect(models(secondProvider)).toEqual([]);
  expect(lists()).toEqual([expect.objectContaining(firstProvider)]);
  await act(async () => button("Sign in").click());
  expect(client.startProviderLogin).toHaveBeenCalledWith({ provider: expect.objectContaining(secondProvider) }, expect.anything());
  expect(client.listProviders).toHaveBeenCalledTimes(2);
  expect(lists()).toContainEqual(expect.objectContaining(secondProvider));
  expect(models(secondProvider)).toEqual(["model-a", "model-b"]);
  expect(apply).not.toHaveBeenCalled();
  await choose(secondProvider, "model-b");
  expect(button("Use model").disabled).toBe(false);
});

it("selects and validates exact provider pairs without merging same-type instances or same-name types", async () => {
  const otherProvider = { type: "anotherprovider", name: "first" };
  vi.mocked(client.listProviders).mockResolvedValueOnce(create(ListProvidersResponseSchema, { providers: [
    { id: firstProvider, available: false },
    { id: secondProvider, available: true },
    { id: otherProvider, available: true },
    { available: true },
  ] }));
  const apply = vi.fn();
  const render = () => act(async () => root.render(picker({ onApply: apply })));
  await render();
  expect([...el.querySelectorAll("[data-provider]")].map(g => g.querySelector(".model-group-heading")?.textContent)).toEqual([
    "customfutureprovider/firstnot configured",
    "customfutureprovider/second",
    "anotherprovider/first",
  ]);
  expect(models(firstProvider)).toEqual([]);
  expect(lists()).toEqual([expect.objectContaining(secondProvider), expect.objectContaining(otherProvider)]);
  expect(button("Use model").disabled).toBe(true);

  await choose(otherProvider, "model-a");
  expect(details()).toContainEqual([expect.objectContaining(otherProvider), "model-a"]);
  expect(checked()).toEqual([[providerKey(otherProvider), "model-a"]]);
  expect(button("Use model").disabled).toBe(false);
  await act(async () => button("Use model").click());
  expect(apply).toHaveBeenLastCalledWith({ provider: expect.objectContaining(otherProvider), model: "model-a", effort: null });

  await choose(secondProvider, "model-a");
  expect(checked()).toEqual([[providerKey(secondProvider), "model-a"]]);
  const [listed, detailed] = [lists().length, details().length];
  await render(); // A fresh but identical status identity must not reset the user's selection, or reload.
  expect(checked()).toEqual([[providerKey(secondProvider), "model-a"]]);
  expect([lists().length, details().length]).toEqual([listed, detailed]);
  expect(client.listProviders).toHaveBeenCalledTimes(1);
  await act(async () => button("Use model").click());
  expect(apply).toHaveBeenLastCalledWith({ provider: expect.objectContaining(secondProvider), model: "model-a", effort: null });
});

it.each([
  { relationship: "same-type instances", previous: firstProvider, selected: secondProvider },
  { relationship: "same-name types", previous: secondProvider, selected: { type: "anotherprovider", name: "second" } },
])("fences held details and superseded successes and failures across $relationship", async ({ previous, selected }) => {
  const calls: {
    provider: ProviderId; model: string; signal: AbortSignal;
    resolve: (info: GetModelInfoResponse) => void; reject: (error: Error) => void;
  }[] = [];
  const listing = (provider: ProviderId) => create(GetModelInfoResponseSchema, sameKey(provider, previous)
    ? { defaultModel: "old-model", models: ["old-model", "old-late-success", "old-late-failure"] }
    : { defaultModel: "selected-model", models: ["selected-model", "selected-alternative"] });
  const sameKey = (a: ProviderId, b: ProviderId) => a.type === b.type && a.name === b.name;
  // Lists answer at once; details are held. Deliberately ignore abort: the
  // picker must guard every late completion itself.
  vi.mocked(client.getModelInfo).mockImplementation((request, options) => {
    const provider = create(ProviderIdentitySchema, request.provider);
    if (!request.model) return Promise.resolve(listing(provider));
    return new Promise<GetModelInfoResponse>((resolve, reject) => {
      calls.push({ provider, model: request.model ?? "", signal: options!.signal!, resolve, reject });
    });
  });
  vi.mocked(client.listProviders).mockResolvedValueOnce(create(ListProvidersResponseSchema, { providers: [
    { id: previous, available: true },
    { id: selected, available: true },
  ] }));
  const apply = vi.fn();
  await act(async () => root.render(picker({ provider: previous, model: "", onApply: apply })));
  expect(calls).toHaveLength(1);
  expect(calls[0]).toMatchObject({ provider: previous, model: "old-model" });
  await act(async () => calls[0].resolve(create(GetModelInfoResponseSchema, {
    defaultModel: "old-model", models: ["old-model", "old-late-success", "old-late-failure"], efforts: ["old-effort"], contextWindow: 11000n,
  })));
  expect(el.querySelector(".model-effort")?.textContent).toContain("old-effort");
  expect(button("Use model").disabled).toBe(false);
  await choose(previous, "old-late-success");
  await choose(previous, "old-late-failure");
  await choose(selected, "selected-model");
  expect(calls).toHaveLength(4);
  expect(calls[1]).toMatchObject({ provider: previous, model: "old-late-success" });
  expect(calls[2]).toMatchObject({ provider: previous, model: "old-late-failure" });
  expect(calls[1].signal.aborted).toBe(true);
  expect(calls[2].signal.aborted).toBe(true);
  expect(calls[3]).toMatchObject({ provider: selected, model: "selected-model" });
  expect(calls[3].signal.aborted).toBe(false);
  expect(el.querySelector(".model-effort")?.textContent).not.toContain("old-effort");
  expect(el.querySelector(".model-effort")?.textContent).not.toContain("11K context");
  expect(button("Use model").disabled).toBe(true);
  await act(async () => button("Use model").click());
  expect(apply).not.toHaveBeenCalled();

  await act(async () => calls[3].resolve(create(GetModelInfoResponseSchema, {
    defaultModel: "selected-model", models: ["selected-model", "selected-alternative"], efforts: ["selected-effort"], contextWindow: 99000n,
  })));
  await act(async () => button("selected-effort").click());
  const expectSelected = () => {
    expect(checked()).toEqual([[providerKey(selected), "selected-model"]]);
    expect(el.querySelector(".model-effort")?.textContent).toContain("selected-effort");
    expect(el.querySelector(".model-effort")?.textContent).toContain("99K context");
    expect(el.textContent).not.toContain("old-effort");
    expect(el.textContent).not.toContain("superseded");
    expect(el.querySelector('[role="alert"]')).toBeNull();
    expect(button("Use model").disabled).toBe(false);
  };
  expectSelected();
  await act(async () => calls[1].resolve(create(GetModelInfoResponseSchema, {
    defaultModel: "superseded-model", models: ["superseded-model"], efforts: ["superseded-effort"], contextWindow: 55000n,
  })));
  expectSelected();
  await act(async () => calls[2].reject(new Error("superseded catalog failure")));
  expectSelected();
  await act(async () => button("Use model").click());
  expect(apply).toHaveBeenCalledExactlyOnceWith({ provider: expect.objectContaining(selected), model: "selected-model", effort: "selected-effort" });
});

it("names a current instance that is no longer configured and will not apply it", async () => {
  const missing = { type: "customfutureprovider", name: "removed" };
  // Same name, another type: listed apart, not merged into the placeholder.
  const sameName = { type: "anotherprovider", name: "removed" };
  vi.mocked(client.listProviders).mockResolvedValueOnce(create(ListProvidersResponseSchema, { providers: [
    { id: secondProvider, available: true },
    { id: sameName, available: true },
  ] }));
  const apply = vi.fn();
  await act(async () => root.render(picker({ provider: missing, onApply: apply })));
  expect([...el.querySelectorAll(".model-group-heading")].map(h => h.textContent)).toEqual([
    "customfutureprovider/removedno longer configured", "customfutureprovider/second", "anotherprovider/removed",
  ]);
  expect(group(missing)).toBeNull(); // A heading only: nothing to choose under it.
  expect(models(sameName)).toEqual(["model-a", "model-b"]);
  expect(lists()).not.toContainEqual(expect.objectContaining(missing));
  expect(button("Use model").disabled).toBe(true);
  await act(async () => button("Use model").click());
  expect(apply).not.toHaveBeenCalled();
  await choose(secondProvider, "model-b");
  await act(async () => button("Use model").click());
  expect(apply).toHaveBeenCalledExactlyOnceWith({ provider: expect.objectContaining(secondProvider), model: "model-b", effort: null });
});

const typeInto = (input: HTMLInputElement, value: string) => {
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, value);
  input.dispatchEvent(new Event("input", { bubbles: true }));
};

it("filters across providers by model or provider name and says when nothing matches", async () => {
  vi.mocked(client.getModelInfo).mockImplementation(async (request) => create(GetModelInfoResponseSchema, request.provider?.name === "second"
    ? { defaultModel: "beta-1", models: ["beta-1", "beta-2"], contextWindow: 10000n, efforts: [] }
    : { defaultModel: "model-a", models: ["model-a", "model-b"], contextWindow: 10000n, efforts: [] }));
  await act(async () => root.render(picker()));
  const search = el.querySelector<HTMLInputElement>('input[aria-label="Search models"]')!;
  const visible = () => [...el.querySelectorAll<HTMLElement>(".model-option")].filter(r => !r.closest("[hidden]")).map(r => r.textContent);
  await act(async () => typeInto(search, "beta-2"));
  expect(visible()).toEqual(["beta-2"]);
  // A provider's name finds all of its models.
  await act(async () => typeInto(search, "second"));
  expect(visible()).toEqual(["beta-1", "beta-2"]);
  await act(async () => typeInto(search, "zzz"));
  expect(visible()).toEqual([]);
  expect(el.textContent).toContain("No matching models.");
});

it("lists the current instance first, then the host's order", async () => {
  await act(async () => root.render(picker({ provider: { ...secondProvider } })));
  expect([...el.querySelectorAll("[data-provider]")].map(g => g.getAttribute("data-provider"))).toEqual([
    providerKey(secondProvider), providerKey(firstProvider),
  ]);
});

it("shows a placeholder until the providers are known and a note while a list loads", async () => {
  let resolve!: (info: GetModelInfoResponse) => void;
  vi.mocked(client.getModelInfo).mockImplementation(() => new Promise<GetModelInfoResponse>(done => { resolve = done; }));
  let providers!: () => void;
  vi.mocked(client.listProviders).mockImplementationOnce(() => new Promise(done => {
    providers = () => done(create(ListProvidersResponseSchema, { providers: [{ id: firstProvider, available: true }] }));
  }));
  await act(async () => root.render(picker({ model: "" })));
  expect(el.querySelectorAll(".model-skeleton i")).toHaveLength(4);
  await act(async () => providers());
  expect(el.querySelector(".model-skeleton")).toBeNull();
  expect(group(firstProvider).querySelector('[role="status"]')?.textContent).toContain("Fetching models…");
  await act(async () => resolve(create(GetModelInfoResponseSchema, { defaultModel: "model-a", models: ["model-a"], contextWindow: 10000n, efforts: [] })));
  expect(models(firstProvider)).toEqual(["model-a"]);
  expect(checked()).toEqual([[providerKey(firstProvider), "model-a"]]);
});

it("wears the vendor's logo for each provider type that serves its models", () => {
  expect(["anthropic", "claude-subscription", "claude-code-sdk", "codex", "gemini", "google-ai-ultra", "antigravity", "deepseek", "kimi-code", "grok-build", "openai-compat"].map(providerLogo))
    .toEqual(["anthropic", "anthropic", "anthropic", "openai", "google", "google", "google", "deepseek", "moonshotai", "xai", "openai-compat"]);
});
