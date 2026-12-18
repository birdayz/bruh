// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create } from "@bufbuild/protobuf";
import {
  McpAction,
  McpHttpTransport,
  McpServerConfigSchema,
  McpServerSchema,
  McpServerState,
  McpSettingsSchema,
} from "@/gen/bruh/web/v1/web_pb";

const rpc = vi.hoisted(() => ({
  listProviders: vi.fn(),
  getProviderQuota: vi.fn(),
  runMcpAction: vi.fn(),
  saveMcpServer: vi.fn(),
  removeMcpServer: vi.fn(),
  saveMcpSettings: vi.fn(),
}));
vi.mock("@/lib/rpc", async (original) => ({
  ...(await original<typeof import("@/lib/rpc")>()),
  client: rpc,
}));
import { HomeStatus } from "./home-status";
import { configOf, formOf, mcpActions } from "./mcp-manager";

let root: Root;
let container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  for (const fn of Object.values(rpc)) fn.mockReset();
  rpc.listProviders.mockResolvedValue({ providers: [] });
  for (const fn of [rpc.runMcpAction, rpc.saveMcpServer, rpc.removeMcpServer, rpc.saveMcpSettings])
    fn.mockResolvedValue({});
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
const button = (name: string) => {
  const found = [...document.querySelectorAll("button")].find(
    (b) => b.textContent?.trim() === name || b.getAttribute("aria-label") === name,
  );
  if (!found) throw new Error(`no button ${name}`);
  return found;
};
const click = (el: Element) => act(async () => (el as HTMLElement).click());
/** Type into a React-controlled field. */
const type = (el: Element, value: string) => act(async () => {
  const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
  Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(el, value);
  el.dispatchEvent(new Event("input", { bubbles: true }));
});
const field = (label: string) => {
  const span = [...document.querySelectorAll(".mcp-field > span")].find((s) => s.textContent === label);
  const input = span?.parentElement?.querySelector("input, textarea, select");
  if (!input) throw new Error(`no field ${label}`);
  return input;
};

const files = create(McpServerSchema, {
  id: "files",
  generation: 7n,
  state: McpServerState.READY,
  transport: "stdio",
  tools: 1,
  configLocation: "/home/me/.bruh/config.yaml",
  catalog: [{ name: "read", description: "Read a file\nwith detail", inputSchema: "{\"type\":\"object\"}" }],
  config: create(McpServerConfigSchema, {
    enabled: true,
    transport: { case: "stdio", value: {
      command: "files-mcp", args: ["--root", "/srv"], env: [{ name: "TOKEN" }],
    } },
  }),
});
const settings = create(McpSettingsSchema, {
  maxOutputBytes: 30000n, catalogTtl: { seconds: 300n }, toolsMcpOnly: true,
});

it("offers what each state allows", () => {
  const labels = (state: McpServerState) => mcpActions(state).map((a) => a.label);
  expect(labels(McpServerState.READY)).toEqual(["Reconnect", "Disable"]);
  expect(labels(McpServerState.DISABLED)).toEqual(["Enable"]);
  expect(labels(McpServerState.AUTHORIZATION_REQUIRED)).toEqual(["Sign in", "Disable"]);
  expect(labels(McpServerState.AUTHORIZING)).toEqual(["Cancel sign-in", "Disable"]);
});

it("sends back values it never saw without one, so the host keeps them", () => {
  const form = formOf("files", files.config);
  expect(form.args).toBe("--root\n/srv");
  form.env.push({ name: "LEVEL", value: "debug", kept: false });
  form.ttl = { mode: "never", seconds: "" };
  const config = configOf(form);
  expect(config.catalogTtl?.never).toBe(true);
  if (config.transport.case !== "stdio") throw new Error("stdio");
  expect(config.transport.value.args).toEqual(["--root", "/srv"]);
  expect(config.transport.value.env.map((v) => [v.name, v.value])).toEqual([
    ["TOKEN", undefined],
    ["LEVEL", "debug"],
  ]);
  const http = configOf({ ...formOf("web", undefined), kind: "http", url: " https://x.example/mcp ",
    transport: McpHttpTransport.SSE, insecure: true });
  if (http.transport.case !== "http") throw new Error("http");
  expect(http.transport.value).toMatchObject({ url: "https://x.example/mcp", transport: McpHttpTransport.SSE, allowInsecureHttp: true });
  expect(http.catalogTtl).toBeUndefined();
});

it("opens a server to act on it, edit it and read its tools, naming the generation shown", async () => {
  await act(async () => root.render(<HomeStatus mcp={[files]} mcpSettings={settings} />));
  await settle();
  await click(button("files: Connected"));
  expect((field("Command") as HTMLInputElement).value).toBe("files-mcp");
  expect((field("Arguments") as HTMLTextAreaElement).value).toBe("--root\n/srv");

  await click(button("Reconnect"));
  expect(rpc.runMcpAction).toHaveBeenCalledWith({
    conversationId: "", serverId: "files", generation: 7n, action: McpAction.RECONNECT,
  });

  expect((button("Save") as HTMLButtonElement).disabled).toBe(true);
  await type(field("Command"), "files-mcp2");
  await click(button("Save"));
  const saved = rpc.saveMcpServer.mock.calls[0][0];
  expect(saved.serverId).toBe("files");
  expect(saved.generation).toBe(7n);
  expect(saved.config.transport.value.command).toBe("files-mcp2");
  expect(saved.config.transport.value.env[0].value).toBeUndefined();

  await click(button("Remove"));
  await click(button("Remove"));
  expect(rpc.removeMcpServer).toHaveBeenCalledWith({ serverId: "files", generation: 7n });

  await click(button("Tools 1"));
  expect(document.querySelector(".mcp-tools")?.textContent).toContain("read");
  expect(document.querySelector(".mcp-tools pre")?.textContent).toContain('"type": "object"');
});

it("shows why an action failed", async () => {
  const { ConnectError } = await import("@connectrpc/connect");
  rpc.runMcpAction.mockRejectedValue(new ConnectError("MCP selection changed; select it again"));
  await act(async () => root.render(<HomeStatus mcp={[files]} mcpSettings={settings} />));
  await click(button("files: Connected"));
  await click(button("Disable"));
  expect(document.querySelector(".mcp-error")?.textContent).toBe("MCP selection changed; select it again");
});

it("adds a server and edits the shared settings", async () => {
  await act(async () => root.render(<HomeStatus mcp={[]} mcpSettings={settings} />));
  await settle();
  await click(button("Add server"));
  const submit = () => [...document.querySelectorAll(".mcp-dialog button[type=submit]")][0] as HTMLButtonElement;
  expect(submit().disabled).toBe(true);
  await type(field("Name"), "bad/name");
  await type(field("Command"), "npx");
  expect(submit().disabled).toBe(true);
  await type(field("Name"), "fs");
  await type(field("Arguments"), "-y\n@modelcontextprotocol/server-filesystem\n");
  await click(submit());
  const added = rpc.saveMcpServer.mock.calls[0][0];
  expect(added.serverId).toBe("fs");
  expect(added.generation).toBeUndefined();
  expect(added.config.transport.value.args).toEqual(["-y", "@modelcontextprotocol/server-filesystem"]);

  await act(async () => root.render(<HomeStatus mcp={[]} mcpSettings={settings} />));
  await click(button("Settings"));
  await type(field("Longest tool output (bytes)"), "4096");
  await click(document.querySelector(".mcp-dialog button[type=submit]")!);
  expect(rpc.saveMcpSettings).toHaveBeenCalledTimes(1);
  const shared = rpc.saveMcpSettings.mock.calls[0][0].settings;
  expect(shared.maxOutputBytes).toBe(4096n);
  expect(shared.catalogTtl.seconds).toBe(300n);
  expect(shared.toolsMcpOnly).toBe(true);
});

it("offers no editing where the host does not say how its servers are configured", async () => {
  await act(async () => root.render(<HomeStatus mcp={[files]} />));
  await settle();
  expect(() => button("Add server")).toThrow();
});
