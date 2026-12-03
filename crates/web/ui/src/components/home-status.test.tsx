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
  getProviderQuota: vi.fn(),
}));
vi.mock("@/lib/rpc", async (original) => ({
  ...(await original<typeof import("@/lib/rpc")>()),
  client: rpc,
}));
import { HomeStatus, resetsIn } from "./home-status";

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
  expect(anthropic).toContain("Not signed in");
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
