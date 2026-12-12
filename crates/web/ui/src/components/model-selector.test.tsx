// @vitest-environment jsdom
import { act, type PropsWithChildren, type HTMLAttributes } from "react";

type FocusHooks = {
  onOpenAutoFocus: (e: Event) => void;
  onInteractOutside: () => void;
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
import { ModelSelector } from "./model-selector";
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
  const found = [...document.querySelectorAll<HTMLButtonElement>("button:not(.model-picker)")].find(b => b.textContent?.trim() === label);
  if (!found) throw new Error(`Missing button ${label}`);
  return found;
}

it.each([true, false])("focuses search only for fine pointers (%s) and restores the opener unless dismissed outside", async fine => {
  vi.stubGlobal("matchMedia", (query: string) => ({ matches: fine && query === "(pointer: fine)" }));
  await act(async () => root.render(<ModelSelector provider={firstProvider} model="model-a" effort={null}
    open onOpenChange={() => {}} disabled={false} pending={false} canCompact onCompact={() => {}} onApply={() => {}} />));
  // The composer's effort button is not the popover's own trigger.
  const opener = el.appendChild(document.createElement("button"));
  const other = el.appendChild(document.createElement("button"));
  opener.focus();
  const open = new Event("openAutoFocus", { cancelable: true });
  focusHooks.onOpenAutoFocus(open);
  expect(open.defaultPrevented).toBe(true);
  expect(document.activeElement).toBe(el.querySelector(fine ? '[aria-label="Search models"]' : '.model-popover'));
  const close = new Event("closeAutoFocus", { cancelable: true });
  focusHooks.onCloseAutoFocus(close);
  expect(close.defaultPrevented).toBe(true);
  expect(document.activeElement).toBe(opener);

  focusHooks.onOpenAutoFocus(open);
  focusHooks.onInteractOutside();
  other.focus();
  focusHooks.onCloseAutoFocus(new Event("closeAutoFocus", { cancelable: true }));
  expect(document.activeElement).toBe(other);
});

it("keeps quota outside catalog validity and performs no quota reads on startup, picker-open, model, effort or redraw", async () => {
  const apply = vi.fn();
  const render = (open: boolean) => act(async () => root.render(<ModelSelector provider={{ ...firstProvider }} model="model-a" effort={null} open={open} onOpenChange={() => {}} disabled={false} pending={false} canCompact onCompact={() => {}} onApply={apply} />));
  await render(false);
  expect(client.listProviders).not.toHaveBeenCalled();
  expect(client.getProviderQuota).not.toHaveBeenCalled();
  await render(true);
  expect(client.listProviders).toHaveBeenCalledTimes(1);
  expect(client.getProviderQuota).not.toHaveBeenCalled();
  await act(async () => button("model-b").click());
  await act(async () => button("high").click());
  await render(true);
  expect(button("model-b").dataset.state).toBe("checked");
  expect(button("high").dataset.state).toBe("checked");
  expect(client.getModelInfo).toHaveBeenCalledTimes(2);
  expect(client.getProviderQuota).not.toHaveBeenCalled();
  expect(button("Use model").disabled).toBe(false);
  await act(async () => button("Subscription quotaView").click());
  expect(client.getProviderQuota).toHaveBeenCalledTimes(1);
  expect(button("Use model").disabled).toBe(false); // Held RPC cannot block the picker.
  await act(async () => button("model-a").click());
  await act(async () => button("low").click());
  expect(client.getProviderQuota).toHaveBeenCalledTimes(1);
  await act(async () => rpc.calls[0].resolve(failedFacts()));
  expect(button("Use model").disabled).toBe(false);
  await act(async () => button("Use model").click());
  expect(apply).toHaveBeenCalledWith({ provider: firstProvider, model: "model-a", effort: "low" });
  expect(document.body.textContent).toContain("timed out");
  expect(client.listProviders).toHaveBeenCalledTimes(1);
  await act(async () => button("Refresh quota").click());
  expect(client.getProviderQuota).toHaveBeenCalledTimes(2);
  const select = document.querySelector('select[aria-label="Provider"]') as HTMLSelectElement;
  await act(async () => { select.value = providerKey(secondProvider); select.dispatchEvent(new Event("change", { bubbles: true })); });
  expect(rpc.calls[1].signal.aborted).toBe(true);
  expect(client.getProviderQuota).toHaveBeenCalledTimes(3);
  expect(rpc.calls[2].provider).toMatchObject(secondProvider);
  await render(false);
  expect(rpc.calls[2].signal.aborted).toBe(true);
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
  await act(async () => root.render(<ModelSelector provider={firstProvider} model="model-a" effort={null} open onOpenChange={() => {}} disabled={false} pending={false} canCompact onCompact={() => {}} onApply={apply} />));
  const select = document.querySelector('select[aria-label="Provider"]') as HTMLSelectElement;
  expect(select.options[1].disabled).toBe(false);
  expect(select.options[1].textContent).toContain("sign-in required");
  await act(async () => {
    select.value = providerKey(secondProvider);
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
  expect(button("Use model").disabled).toBe(true);
  await act(async () => button("Sign in").click());
  expect(client.startProviderLogin).toHaveBeenCalledWith({ provider: expect.objectContaining(secondProvider) }, expect.anything());
  expect(client.listProviders).toHaveBeenCalledTimes(2);
  expect(client.getModelInfo).toHaveBeenLastCalledWith({ provider: expect.objectContaining(secondProvider), model: "" }, expect.anything());
  expect(button("Use model").disabled).toBe(false);
  expect(apply).not.toHaveBeenCalled();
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
  const render = () => act(async () => root.render(<ModelSelector provider={{ ...firstProvider }} model="model-a" effort={null} open onOpenChange={() => {}} disabled={false} pending={false} canCompact onCompact={() => {}} onApply={apply} />));
  await render();
  const select = document.querySelector('select[aria-label="Provider"]') as HTMLSelectElement;
  expect([...select.options].map(option => [option.textContent, option.disabled])).toEqual([
    ["customfutureprovider/first · not configured", true],
    ["customfutureprovider/second", false],
    ["anotherprovider/first", false],
  ]);
  expect(select.value).toBe(providerKey(firstProvider));
  expect(button("Use model").disabled).toBe(true);
  expect(client.getModelInfo).toHaveBeenLastCalledWith({ provider: firstProvider, model: "model-a" }, expect.anything());

  await act(async () => { select.value = providerKey(otherProvider); select.dispatchEvent(new Event("change", { bubbles: true })); });
  expect(client.getModelInfo).toHaveBeenLastCalledWith({ provider: expect.objectContaining(otherProvider), model: "" }, expect.anything());
  expect(button("Use model").disabled).toBe(false);
  await act(async () => button("Use model").click());
  expect(apply).toHaveBeenLastCalledWith({ provider: expect.objectContaining(otherProvider), model: "model-a", effort: null });

  await act(async () => { select.value = providerKey(secondProvider); select.dispatchEvent(new Event("change", { bubbles: true })); });
  expect(client.getModelInfo).toHaveBeenLastCalledWith({ provider: expect.objectContaining(secondProvider), model: "" }, expect.anything());
  await render(); // A fresh but identical status identity must not reset the user's selection.
  expect(client.getModelInfo).toHaveBeenCalledTimes(3);
  expect(select.value).toBe(providerKey(secondProvider));
  await act(async () => button("Use model").click());
  expect(apply).toHaveBeenLastCalledWith({ provider: expect.objectContaining(secondProvider), model: "model-a", effort: null });
});

it.each([
  { relationship: "same-type instances", previous: firstProvider, selected: secondProvider },
  { relationship: "same-name types", previous: secondProvider, selected: { type: "anotherprovider", name: "second" } },
])("fences held catalogs and superseded successes and failures across $relationship", async ({ previous, selected }) => {
  const calls: {
    provider: ProviderId; model: string; signal: AbortSignal;
    resolve: (info: GetModelInfoResponse) => void; reject: (error: Error) => void;
  }[] = [];
  // Deliberately ignore abort: the picker must guard every late completion itself.
  vi.mocked(client.getModelInfo).mockImplementation((request, options) => new Promise<GetModelInfoResponse>((resolve, reject) => {
    calls.push({ provider: create(ProviderIdentitySchema, request.provider), model: request.model ?? "", signal: options!.signal!, resolve, reject });
  }));
  vi.mocked(client.listProviders).mockResolvedValueOnce(create(ListProvidersResponseSchema, { providers: [
    { id: previous, available: true },
    { id: selected, available: true },
  ] }));
  const apply = vi.fn();
  await act(async () => root.render(<ModelSelector provider={previous} model="" effort={null} open onOpenChange={() => {}} disabled={false} pending={false} canCompact onCompact={() => {}} onApply={apply} />));
  expect(calls).toHaveLength(1);
  expect(calls[0]).toMatchObject({ provider: previous, model: "" });
  await act(async () => calls[0].resolve(create(GetModelInfoResponseSchema, {
    defaultModel: "old-model", models: ["old-model", "old-late-success", "old-late-failure"], efforts: ["old-effort"], contextWindow: 11000n,
  })));
  expect(el.querySelector(".model-options")?.textContent).toContain("old-model");
  expect(el.querySelector(".model-effort")?.textContent).toContain("old-effort");
  expect(button("Use model").disabled).toBe(false);
  await act(async () => button("old-late-success").click());
  await act(async () => button("old-late-failure").click());
  const select = document.querySelector('select[aria-label="Provider"]') as HTMLSelectElement;
  await act(async () => { select.value = providerKey(selected); select.dispatchEvent(new Event("change", { bubbles: true })); });
  expect(calls).toHaveLength(4);
  expect(calls[1]).toMatchObject({ provider: previous, model: "old-late-success" });
  expect(calls[2]).toMatchObject({ provider: previous, model: "old-late-failure" });
  expect(calls[1].signal.aborted).toBe(true);
  expect(calls[2].signal.aborted).toBe(true);
  expect(calls[3]).toMatchObject({ provider: selected, model: "" });
  expect(calls[3].signal.aborted).toBe(false);
  expect(el.querySelectorAll(".model-option")).toHaveLength(0);
  expect(el.querySelector(".model-options")?.textContent).toContain("Fetching models");
  expect(el.querySelector(".model-effort")?.textContent).not.toContain("old-effort");
  expect(el.querySelector(".model-effort")?.textContent).not.toContain("11K context");
  expect(button("Use model").disabled).toBe(true);
  await act(async () => button("Use model").click());
  expect(apply).not.toHaveBeenCalled();

  await act(async () => calls[3].resolve(create(GetModelInfoResponseSchema, {
    defaultModel: "selected-model", models: ["selected-model", "selected-alternative"], efforts: ["selected-effort"], contextWindow: 99000n,
  })));
  await act(async () => button("selected-effort").click());
  const expectSelectedCatalog = () => {
    expect([...el.querySelectorAll(".model-option")].map(option => option.textContent)).toEqual(["selected-model", "selected-alternative"]);
    expect(el.querySelector(".model-effort")?.textContent).toContain("selected-effort");
    expect(el.querySelector(".model-effort")?.textContent).toContain("99K context");
    expect(el.textContent).not.toContain("old-effort");
    expect(el.textContent).not.toContain("superseded");
    expect(el.querySelector('[role="alert"]')).toBeNull();
    expect(button("Use model").disabled).toBe(false);
  };
  expectSelectedCatalog();
  await act(async () => calls[1].resolve(create(GetModelInfoResponseSchema, {
    defaultModel: "superseded-model", models: ["superseded-model"], efforts: ["superseded-effort"], contextWindow: 55000n,
  })));
  expectSelectedCatalog();
  await act(async () => calls[2].reject(new Error("superseded catalog failure")));
  expectSelectedCatalog();
  await act(async () => button("Use model").click());
  expect(apply).toHaveBeenCalledExactlyOnceWith({ provider: expect.objectContaining(selected), model: "selected-model", effort: "selected-effort" });
});

it("retains the full current identity placeholder when it is absent from a nonempty provider list", async () => {
  const missing = { type: "customfutureprovider", name: "removed" };
  const sameName = { type: "anotherprovider", name: "removed" };
  vi.mocked(client.listProviders).mockResolvedValueOnce(create(ListProvidersResponseSchema, { providers: [
    { id: secondProvider, available: true },
    { id: sameName, available: true },
  ] }));
  const apply = vi.fn();
  await act(async () => root.render(<ModelSelector provider={missing} model="model-a" effort={null} open onOpenChange={() => {}} disabled={false} pending={false} canCompact onCompact={() => {}} onApply={apply} />));
  const select = document.querySelector('select[aria-label="Provider"]') as HTMLSelectElement;
  expect([...select.options].map(option => option.textContent)).toEqual([
    "customfutureprovider/removed", "customfutureprovider/second", "anotherprovider/removed",
  ]);
  expect(select.disabled).toBe(false);
  expect(select.value).toBe(providerKey(missing));
  expect(select.selectedOptions[0].textContent).toBe("customfutureprovider/removed");
  expect(button("Use model").disabled).toBe(true);
  await act(async () => button("Use model").click());
  expect(apply).not.toHaveBeenCalled();

  await act(async () => { select.value = providerKey(secondProvider); select.dispatchEvent(new Event("change", { bubbles: true })); });
  expect(select.value).toBe(providerKey(secondProvider));
  expect(select.selectedOptions[0].textContent).toBe("customfutureprovider/second");
  expect([...select.options].map(option => option.textContent)).not.toContain("customfutureprovider/removed");
  expect(client.getModelInfo).toHaveBeenLastCalledWith({ provider: expect.objectContaining(secondProvider), model: "" }, expect.anything());
  expect(button("Use model").disabled).toBe(false);
  await act(async () => button("Use model").click());
  expect(apply).toHaveBeenCalledExactlyOnceWith({ provider: expect.objectContaining(secondProvider), model: "model-a", effort: null });
});

const typeInto = (input: HTMLInputElement, value: string) => {
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, value);
  input.dispatchEvent(new Event("input", { bubbles: true }));
};

it("counts the models, filters them, and says why a list is empty", async () => {
  const render = () => act(async () => root.render(<ModelSelector provider={{ ...firstProvider }} model="model-a" effort={null} open onOpenChange={() => {}} disabled={false} pending={false} canCompact onCompact={() => {}} onApply={() => {}} />));
  await render();
  expect(el.querySelector(".model-popover-heading")?.textContent).toBe("Model settings");
  expect(el.querySelector(".model-list-heading .model-meta")?.textContent).toBe("2 models");
  const search = el.querySelector<HTMLInputElement>('input[aria-label="Search models"]')!;
  await act(async () => typeInto(search, "b"));
  expect(el.querySelector(".model-list-heading .model-meta")?.textContent).toBe("1 of 2");
  expect([...el.querySelectorAll(".model-option")].map(option => option.textContent)).toEqual(["model-b"]);
  await act(async () => typeInto(search, "zzz"));
  expect(el.querySelector(".model-options")?.textContent).toContain("No matching models. Try another name.");
  expect(el.querySelector(".model-skeleton")).toBeNull();
});

it("holds the list's place with rows and a status while the catalogue loads", async () => {
  let resolve!: (info: GetModelInfoResponse) => void;
  vi.mocked(client.getModelInfo).mockImplementation(() => new Promise<GetModelInfoResponse>(done => { resolve = done; }));
  await act(async () => root.render(<ModelSelector provider={{ ...firstProvider }} model="" effort={null} open onOpenChange={() => {}} disabled={false} pending={false} canCompact onCompact={() => {}} onApply={() => {}} />));
  expect(el.querySelectorAll(".model-skeleton i")).toHaveLength(4);
  expect(el.querySelector(".model-skeleton")?.getAttribute("aria-hidden")).toBe("true");
  expect(el.querySelector('.model-options [role="status"]')?.textContent).toBe("Fetching models…");
  expect(el.querySelectorAll(".model-option")).toHaveLength(0);
  await act(async () => resolve(create(GetModelInfoResponseSchema, { defaultModel: "model-a", models: ["model-a"], contextWindow: 10000n, efforts: [] })));
  expect(el.querySelector(".model-skeleton")).toBeNull();
  expect(el.querySelector(".model-list-heading .model-meta")?.textContent).toBe("1 model");
  expect(el.querySelector(".model-effort")?.textContent).toContain("This model manages its own reasoning effort.");
});
