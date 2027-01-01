// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create } from "@bufbuild/protobuf";
import {
  McpServerSchema,
  McpServerState,
  QuotaErrorKind,
  QuotaStatus,
} from "@/gen/bruh/web/v1/web_pb";

const rpc = vi.hoisted(() => ({
  listProviders: vi.fn(),
  startProviderLogin: vi.fn(),
  getProviderQuota: vi.fn(),
}));
vi.mock("@/lib/rpc", async (original) => ({
  ...(await original<typeof import("@/lib/rpc")>()),
  client: rpc,
}));
import { agoText, HomeStatus, resetsIn } from "./home-status";

let root: Root;
let container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  rpc.listProviders.mockReset();
  rpc.getProviderQuota.mockReset();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});
const settle = () => act(async () => new Promise((resolve) => setTimeout(resolve, 0)));
const rows = (panel: string) =>
  [...container.querySelectorAll(`[aria-label="${panel}"] .status-row`)].map((row) => row.textContent);

const inTwoHours = new Date(Date.now() + 2 * 3600_000 + 30_000).toISOString();

it("shows each provider's readiness and what is left of its subscription, reading again on Refresh", async () => {
  rpc.listProviders.mockResolvedValue({ providers: [
    { id: { type: "kimi-code", name: "default" }, available: true, defaultModel: "k3" },
    { id: { type: "openai-compat", name: "work" }, available: true, defaultModel: "" },
    { id: { type: "anthropic", name: "default" }, available: false, defaultModel: "claude-sonnet-4-6" },
  ] });
  rpc.getProviderQuota.mockImplementation(async ({ provider }: { provider: { type: string } }) => ({
    report: provider.type === "kimi-code"
      ? { status: QuotaStatus.READY, snapshot: { observedAt: new Date().toISOString(), meters: [
          { sourceLabel: "5h limit", measure: { kind: { case: "usedFraction", value: 0.25 } }, resetsAt: inTwoHours, sourceScopeLabels: [] },
          { sourceWindowLabel: "weekly", measure: { kind: { case: "usedFraction", value: 0.95 } }, sourceScopeLabels: ["Pro models"] },
        ] }, freshFor: { seconds: 60n, nanos: 0 } }
      : { status: QuotaStatus.FAILED, error: { kind: QuotaErrorKind.AUTHENTICATION_REQUIRED } },
  }));
  await act(async () => root.render(<HomeStatus mcp={[]} />));
  await settle();
  const [kimi, compat, anthropic] = rows("Providers");
  expect(kimi).toContain("kimi-code");
  expect(kimi).not.toContain("kimi-code/default");
  expect(compat).toContain("openai-compat/work");
  expect(kimi).toContain("k3");
  expect(kimi).toContain("Ready");
  expect(kimi).toContain("5h limit");
  expect(kimi).toContain("75% left");
  expect(kimi).toContain("resets in 2h");
  expect(kimi).toContain("Weekly · Pro models");
  expect(kimi).toContain("5% left");
  expect(container.querySelectorAll(".usage-meter")[1].getAttribute("data-tone")).toBe("critical");
  expect(compat).toContain("Usage needs signing in again");
  expect(anthropic).toContain("Unavailable");
  expect(anthropic).not.toContain("signed in");
  expect(container.querySelector('[aria-label="Providers"] header')?.textContent).toContain("2/3 ready");
  // Only available providers are asked, once each, and not forced.
  expect(rpc.getProviderQuota).toHaveBeenCalledTimes(2);
  expect(rpc.getProviderQuota.mock.calls.every(([request]) => request.refresh === false)).toBe(true);
  await act(async () => container.querySelector<HTMLButtonElement>(".status-refresh")!.click());
  await settle();
  expect(rpc.getProviderQuota).toHaveBeenCalledTimes(4);
  expect(rpc.getProviderQuota.mock.calls.slice(2).every(([request]) => request.refresh === true)).toBe(true);
});

it("lists the host's MCP servers with their state, and how many are connected", async () => {
  rpc.listProviders.mockResolvedValue({ providers: [] });
  const server = (id: string, state: McpServerState, extra: object = {}) =>
    create(McpServerSchema, { id, state, transport: "stdio", ...extra });
  await act(async () => root.render(<HomeStatus mcp={[
    server("music", McpServerState.READY, { tools: 12 }),
    server("crm-dev", McpServerState.AUTHORIZATION_REQUIRED, { transport: "HTTP", detail: "Authenticate to use this MCP server" }),
    server("files", McpServerState.READY, { tools: 1 }),
    server("old", McpServerState.DISABLED),
    server("flaky", McpServerState.DEGRADED, { detail: "initialize timed out" }),
  ]} />));
  await settle();
  expect(container.querySelector('[aria-label="MCP servers"] header')?.textContent).toContain("2/4 connected");
  expect(rows("MCP servers")).toEqual([
    "crm-devHTTPNeeds sign-inAuthenticate to use this MCP server",
    "filesstdio1 toolConnected",
    "flakystdioFailinginitialize timed out",
    "musicstdio12 toolsConnected",
    "oldstdioDisabled",
  ]);
  expect(container.querySelector('[aria-label="Providers"]')?.textContent).toContain("No providers configured.");
});

it("says when MCP servers are not known yet or there are none", async () => {
  rpc.listProviders.mockResolvedValue({ providers: [] });
  await act(async () => root.render(<HomeStatus mcp={null} />));
  expect(container.querySelector('[aria-label="MCP servers"]')?.textContent).toContain("Loading…");
  await act(async () => root.render(<HomeStatus mcp={[]} />));
  expect(container.querySelector('[aria-label="MCP servers"]')?.textContent).toContain("No MCP servers configured.");
});

const reading = (meters: object[], extra: object = {}) => ({
  status: QuotaStatus.READY,
  snapshot: { observedAt: new Date().toISOString(), meters },
  age: { seconds: 4n, nanos: 0 },
  freshFor: { seconds: 600n, nanos: 0 },
  ...extra,
});
const used = (sourceLabel: string, value: number) => ({
  sourceLabel,
  sourceScopeLabels: [],
  measure: { kind: { case: "usedFraction", value } },
});
const providerRows = () => [...container.querySelectorAll('[aria-label="Providers"] .status-row')];
const name = (row: Element) => row.querySelector("strong")?.textContent;

it("lists ready providers first, each group in the server's order, and unavailable ones as single rows", async () => {
  const provider = (type: string, available: boolean) => ({ id: { type, name: "default" }, available, defaultModel: `${type}-model` });
  rpc.listProviders.mockResolvedValue({ providers: [
    provider("off-a", false), provider("on-b", true), provider("off-c", false), provider("on-d", true), provider("off-e", false),
  ] });
  rpc.getProviderQuota.mockResolvedValue({ report: reading([used("5 hours", 0.5)]) });
  await act(async () => root.render(<HomeStatus mcp={[]} />));
  await settle();
  expect(providerRows().map(name)).toEqual(["on-b", "on-d", "off-a", "off-c", "off-e"]);
  expect(container.querySelector('[aria-label="Providers"] header')?.textContent).toContain("2/5 ready");
  const [ready, , off] = providerRows();
  expect(ready.querySelector(".usage-meter")).not.toBeNull();
  expect(off.textContent).toBe("off-aoff-a-modelUnavailable");
  expect(off.querySelector("ul, p")).toBeNull();
  expect(rpc.getProviderQuota).toHaveBeenCalledTimes(2);
});

it("discards the previous account's usage after a save to the same instance", async () => {
  const id = { type: "example", name: "default" };
  rpc.listProviders.mockResolvedValue({ providers: [{ id, available: true }] });
  rpc.getProviderQuota.mockResolvedValueOnce({ report: reading([used("Daily", 0.25)]) })
    .mockResolvedValueOnce({ report: reading([used("Daily", 0.8)]) });
  await act(async () => root.render(<HomeStatus mcp={[]} setupRevision={0} />));
  expect(providerRows()[0].textContent).toContain("75% left");
  await act(async () => root.render(<HomeStatus mcp={[]} setupRevision={1} />));
  expect(providerRows()[0].textContent).toContain("20% left");
  expect(rpc.getProviderQuota).toHaveBeenCalledTimes(2);
});

it("keeps interactive sign-in on unavailable rows and refreshes the list on completion", async () => {
  const id = { type: "example", name: "default" };
  rpc.listProviders.mockResolvedValueOnce({ providers: [{ id, available: false, interactiveLogin: true }] })
    .mockResolvedValueOnce({ providers: [{ id, available: true }] });
  rpc.startProviderLogin.mockImplementationOnce(async function* () {
    yield { update: { case: "completed" } };
  });
  rpc.getProviderQuota.mockResolvedValue({ report: reading([used("Daily", 0.25)]) });
  await act(async () => root.render(<HomeStatus mcp={[]} />));
  const signIn = container.querySelector<HTMLButtonElement>('[aria-label="Sign in to example"]')!;
  expect(signIn.closest('.provider-row')?.getAttribute("data-state")).toBe("off");
  await act(async () => signIn.click());
  await settle();
  expect(rpc.listProviders).toHaveBeenCalledTimes(2);
  expect(container.querySelector(".provider-sign-in")).toBeNull();
  expect(providerRows()[0].textContent).toContain("75% left");
});

it("does not read usage or offer Refresh when no provider is available", async () => {
  rpc.listProviders.mockResolvedValue({ providers: [{ id: { type: "off", name: "work" }, available: false, defaultModel: "" }] });
  await act(async () => root.render(<HomeStatus mcp={[]} />));
  await settle();
  expect(rpc.getProviderQuota).not.toHaveBeenCalled();
  expect(container.querySelector<HTMLButtonElement>(".status-refresh")!.disabled).toBe(true);
  expect(providerRows().map((row) => row.textContent)).toEqual(["off/workUnavailable"]);
});

it("marks a reading stale only when the server's freshness has run out, and says how old it is", async () => {
  rpc.listProviders.mockResolvedValue({ providers: ["fresh", "stale", "failed"].map((type) => ({ id: { type, name: "default" }, available: true, defaultModel: "" })) });
  rpc.getProviderQuota.mockImplementation(async ({ provider }: { provider: { type: string } }) => ({
    report: provider.type === "fresh"
      // Four minutes old but still inside its freshness: current, whatever its age.
      ? reading([used("5 hours", 0.25)], { age: { seconds: 240n, nanos: 0 }, freshFor: { seconds: 600n, nanos: 0 } })
      : provider.type === "stale"
        ? reading([used("5 hours", 0.25)], { age: { seconds: 720n, nanos: 0 }, freshFor: { seconds: 0n, nanos: 0 } })
        : reading([used("5 hours", 0.25)], { status: QuotaStatus.FAILED, error: { kind: QuotaErrorKind.TIMEOUT }, age: { seconds: 3900n, nanos: 0 }, freshFor: { seconds: 600n, nanos: 0 } }),
  }));
  await act(async () => root.render(<HomeStatus mcp={[]} />));
  await settle();
  const [fresh, stale, failed] = providerRows();
  expect(fresh.textContent).toContain("75% left");
  expect(fresh.textContent).not.toContain("Stale");
  expect(fresh.querySelector(".usage-meters")!.getAttribute("data-stale")).toBe("false");
  expect(stale.textContent).toContain("75% left");
  expect(stale.querySelector(".usage-foot")!.textContent).toBe("Stale · last known 12m ago");
  expect(stale.querySelector(".usage-meters")!.getAttribute("data-stale")).toBe("true");
  // A failed read keeps showing its last reading, and says both things.
  expect(failed.querySelector(".usage-foot")!.textContent).toBe("Usage check timed outStale · last known 1h 5m ago");
  expect(failed.querySelector(".usage-meters")!.getAttribute("data-stale")).toBe("true");
});

it("shows allowances without a bar as plain amounts, and bars with their value for assistive technology", async () => {
  rpc.listProviders.mockResolvedValue({ providers: [{ id: { type: "odd", name: "default" }, available: true, defaultModel: "" }] });
  const meter = (sourceLabel: string, kind: object, extra: object = {}) => ({ sourceLabel, sourceScopeLabels: [], measure: { kind }, ...extra });
  rpc.getProviderQuota.mockResolvedValue({ report: reading([
    used("Daily", 0.4),
    meter("Credits", { case: "remainingAmount", value: { value: 1250n, unit: "credits" } }),
    meter("Open", { case: "unlimited", value: {} }),
    meter("Burst", { case: "unknown", value: {} }, { limitReached: true }),
    meter("Mystery", { case: "unknown", value: {} }),
  ]) });
  await act(async () => root.render(<HomeStatus mcp={[]} />));
  await settle();
  const lines = [...container.querySelectorAll(".usage-meter")];
  expect(lines.map((line) => line.querySelector(".usage-amount")!.textContent)).toEqual(["60% left", "1250 credits left", "Unlimited", "Limit reached", "Unknown"]);
  expect(lines.map((line) => line.getAttribute("data-bar"))).toEqual([null, "none", "none", "none", "none"]);
  expect(container.querySelectorAll('[role="meter"]')).toHaveLength(1);
  expect(container.querySelector('[role="meter"]')!.getAttribute("aria-valuetext")).toBe("60% left");
  expect(lines[3].getAttribute("data-tone")).toBe("critical");
});

it("stacks the sections when either list is long, and does not count a handful as long", async () => {
  const provider = (index: number) => ({ id: { type: `p${index}`, name: "default" }, available: true, defaultModel: "" });
  rpc.getProviderQuota.mockResolvedValue({ report: reading([]) });
  const servers = (count: number) => Array.from({ length: count }, (_, index) =>
    create(McpServerSchema, { id: `s${index}`, state: McpServerState.READY, transport: "stdio" }));
  const sizes = () => [...container.querySelectorAll(".status-panel")].map((panel) => panel.getAttribute("data-size"));
  rpc.listProviders.mockResolvedValue({ providers: Array.from({ length: 6 }, (_, index) => provider(index)) });
  await act(async () => root.render(<HomeStatus mcp={servers(15)} />));
  await settle();
  expect(sizes()).toEqual([null, null]);
  rpc.listProviders.mockResolvedValue({ providers: Array.from({ length: 7 }, (_, index) => provider(index)) });
  await act(async () => root.unmount());
  root = createRoot(container);
  await act(async () => root.render(<HomeStatus mcp={servers(16)} />));
  await settle();
  expect(sizes()).toEqual(["many", "many"]);
});

it("leaves the counts out of the headings when there is nothing to count", async () => {
  rpc.listProviders.mockResolvedValue({ providers: [] });
  await act(async () => root.render(<HomeStatus mcp={[]} />));
  await settle();
  expect(container.querySelector('[aria-label="Providers"] h2')?.textContent).toBe("Providers ");
  expect(container.querySelector('[aria-label="MCP servers"] h2')?.textContent).toBe("MCP servers ");
});

it("says how long ago a reading was taken", () => {
  expect(agoText(45_000)).toBe("45s ago");
  expect(agoText(12 * 60_000 + 59_000)).toBe("12m ago");
  expect(agoText(125 * 60_000)).toBe("2h 5m ago");
  expect(agoText((2 * 1440 + 60) * 60_000)).toBe("2d 1h ago");
});

it("says when a reset is due", () => {
  const now = Date.UTC(2026, 0, 1);
  const at = (minutes: number) => new Date(now + minutes * 60_000).toISOString();
  expect(resetsIn(at(-5), now)).toBe("now");
  expect(resetsIn(at(42), now)).toBe("in 42m");
  expect(resetsIn(at(125), now)).toBe("in 2h 5m");
  expect(resetsIn(at(120), now)).toBe("in 2h");
  expect(resetsIn(at(3 * 1440 + 60), now)).toBe("in 3d 1h");
  expect(resetsIn("not a time", now)).toBeUndefined();
});
