// @vitest-environment jsdom
import { act, type HTMLAttributes, type PropsWithChildren, type ReactElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, onTestFinished, vi } from "vitest";
import { create, fromJson, toJsonString, type JsonObject } from "@bufbuild/protobuf";
import { PanelSchema, PanelStep_State as StepState, PanelTable_Align as Align, PanelTone as Tone } from "@/gen/bruh/web/v1/panel_pb";
import type { Any } from "@bufbuild/protobuf/wkt";
import { CommitSchema, PushSchema } from "@/gen/bruh/web/v1/effects_pb";
import { packEffect } from "@/lib/chat";
import { Code, ConnectError } from "@connectrpc/connect";
import {
  AgentState,
  AgentSchema,
  ConfigureRequestSchema,
  ConfigureResponseSchema,
  GetModelInfoResponseSchema,
  ListProvidersResponseSchema,
  ProviderNotReadySchema,
  GetProviderSetupResponseSchema,
  SaveProviderSetupResponseSchema,
  BrowserControl,
  BrowserControlAction,
  EntrySchema,
  McpServerState,
  Message_Role,
  Notice_Level,
  SecretDecision,
  SecretItemKind,
  SecretOriginMatch,
  SecretStateSchema,
  SnapshotSchema,
  VaultState,
  SessionSwitchSchema,
  SessionSwitchState,
  WatchResponseSchema,
  type TranscriptCursor,
  type WatchResponse,
} from "./gen/bruh/web/v1/web_pb";

// Transcript rendering is not involved in the composer.
vi.mock("./components/transcript", () => ({ TranscriptBlock: ({ block, pushed }: { block: { text: string; output?: string }; pushed?: string }) => <div className="test-transcript" data-pushed={pushed}>{block.text}{block.output}</div> }));
const cachedRows = vi.hoisted(() => new Map<string, Uint8Array>());
vi.mock("./lib/transcript-storage", () => ({ transcriptStorage: {
  get: vi.fn(async (id: string) => cachedRows.get(id)),
  put: vi.fn(async (id: string, bytes: Uint8Array) => { cachedRows.set(id, bytes); }),
  clear: vi.fn(async () => { cachedRows.clear(); }),
} }));
// Menu focus/portal mechanics are Radix's concern; keep the actual row callback
// and Dialog/composer here without two competing modal focus scopes in jsdom.
vi.mock("./components/ui/dropdown-menu", () => ({
  DropdownMenu: ({ children }: { children: React.ReactNode }) => <>{children}</>,
  DropdownMenuTrigger: ({ children }: { children: React.ReactNode }) => <>{children}</>,
  DropdownMenuContent: ({ children, onCloseAutoFocus }: PropsWithChildren<{ onCloseAutoFocus?: (e: Event) => void }>) => (
    <div onClick={() => {
      if (!onCloseAutoFocus) return;
      const close = new Event("closeAutoFocus", { cancelable: true });
      onCloseAutoFocus(close);
      if (!close.defaultPrevented) container.querySelector<HTMLButtonElement>('[aria-label="Workspace menu"]')?.focus();
    }}>{children}</div>
  ),
  DropdownMenuItem: ({ children, onClick, disabled }: PropsWithChildren<{ onClick?: () => void; disabled?: boolean }>) => (
    <button role="menuitem" disabled={disabled} onClick={onClick}>{children}</button>
  ),
}));

/** Each anchor the picker was given, newest last. */
const anchors = vi.hoisted(() => [] as ({ current: unknown } | undefined)[]);
// Keep the real picker and its controlled open state, not Popover's jsdom geometry.
vi.mock("radix-ui", async original => {
  const actual = await original<typeof import("radix-ui")>();
  const { cloneElement, createContext, useContext, useEffect, useRef } = await import("react");
  const Open = createContext({ open: false, onOpenChange: (_open: boolean) => {} });
  type Hooks = { onOpenAutoFocus?: (e: Event) => void; onCloseAutoFocus?: (e: Event) => void };
  return { ...actual, Popover: {
    Root: ({ children, open, onOpenChange }: PropsWithChildren<{ open: boolean; onOpenChange: (open: boolean) => void }>) => <Open.Provider value={{ open, onOpenChange }}>{children}</Open.Provider>,
    Trigger: ({ children }: { children: ReactElement<{ onClick: () => void }> }) => {
      const { open, onOpenChange } = useContext(Open);
      return cloneElement(children, { onClick: () => onOpenChange(!open) });
    },
    Anchor: ({ virtualRef }: { virtualRef?: { current: unknown } }) => {
      anchors.push(virtualRef);
      return null;
    },
    Portal: ({ children }: PropsWithChildren) => useContext(Open).open ? children : null,
    // Radix's focus hooks, run as it runs them: on opening and on closing.
    Content: ({ children, className, "aria-label": label, onOpenAutoFocus, onCloseAutoFocus, ref }: PropsWithChildren<HTMLAttributes<HTMLDivElement> & Hooks & { ref?: React.Ref<HTMLDivElement> }>) => {
      const hooks = useRef<Hooks>({});
      hooks.current = { onOpenAutoFocus, onCloseAutoFocus };
      useEffect(() => {
        const open = new Event("openAutoFocus", { cancelable: true });
        hooks.current.onOpenAutoFocus?.(open);
        return () => hooks.current.onCloseAutoFocus?.(new Event("closeAutoFocus", { cancelable: true }));
      }, []);
      return <div ref={ref} className={className} aria-label={label} tabIndex={-1}>{children}</div>;
    },
    Close: ({ children, ...props }: PropsWithChildren<HTMLAttributes<HTMLButtonElement>>) => {
      const { onOpenChange } = useContext(Open);
      return <button {...props} onClick={() => onOpenChange(false)}>{children}</button>;
    },
  } };
});

/** One Watch stream the test feeds. */
class Stream {
  queue: WatchResponse[] = [];
  wake: (() => void) | null = null;
  error: unknown = null;
  constructor(
    public id: string,
    public signal: AbortSignal,
    /** Bytes of the response arrived. */
    public progress: () => void = () => {},
    public transcriptCache: TranscriptCursor[] = [],
  ) {
    signal.addEventListener("abort", () => this.wake?.());
  }
  push(update: WatchResponse["update"]) {
    this.queue.push(create(WatchResponseSchema, { update }));
    this.wake?.();
  }
  /** The server ends the stream with an error. */
  fail(error: unknown) {
    this.error = error;
    this.wake?.();
  }
  async *iterate() {
    while (!this.signal.aborted) {
      if (this.error) throw this.error;
      const next = this.queue.shift();
      if (next) yield next;
      else await new Promise<void>((resolve) => (this.wake = resolve));
    }
  }
}
const rpc = vi.hoisted(() => ({
  streams: [] as unknown[],
  lists: [] as unknown[],
  hosts: [] as AbortSignal[],
  /** What each WatchHost stream sends. */
  mcp: [] as unknown[],
  created: 0,
}));
/** One WatchConversations stream the test feeds. */
class ListStream {
  queue: { case: string; value: unknown }[] = [];
  wake: (() => void) | null = null;
  error: unknown = null;
  constructor(public signal: AbortSignal) {
    signal.addEventListener("abort", () => this.wake?.());
  }
  push(update: { case: "snapshot" | "changed" | "heartbeat"; value: unknown }) {
    this.queue.push(update);
    this.wake?.();
  }
  fail(error: unknown) {
    this.error = error;
    this.wake?.();
  }
  async *iterate(first: () => Promise<{ conversations: unknown[] }>) {
    // The list starts whole: what the listConversations fixture holds.
    yield { update: { case: "snapshot", value: await first() } };
    while (!this.signal.aborted) {
      if (this.error) throw this.error;
      const next = this.queue.shift();
      if (next) yield { update: next };
      else await new Promise<void>((resolve) => (this.wake = resolve));
    }
  }
}
vi.mock("./lib/rpc", async (original) => {
  const actual = await original<typeof import("./lib/rpc")>();
  // Not called by the app: the first list each WatchConversations stream sends.
  const listConversations = vi.fn(async (_request?: unknown, _options?: unknown) => ({ conversations: [] as unknown[] }));
  return {
    ...actual,
    withProgress: (onProgress: () => void) => ({ onProgress }),
    client: {
      getAccount: vi.fn(async () => ({ cwd: "/fixture", maxUploadBytes: 5n * 1024n * 1024n })),
      listConversations,
      createConversation: vi.fn(async () => ({ id: `new-${++rpc.created}` })),
      forkConversation: vi.fn(async () => ({ id: "fork-1", sourcePublication: 7n, recordCount: 11n })),
      send: vi.fn(async () => ({})),
      configure: vi.fn(),
      listProviders: vi.fn(),
      getProviderSetup: vi.fn(),
      saveProviderSetup: vi.fn(),
      getModelInfo: vi.fn(),
      renameConversation: vi.fn(async () => ({ title: "", revision: 9n })),
      stop: vi.fn(async () => ({})),
      reportPanelView: vi.fn(async () => ({})),
      forceSwitch: vi.fn(async () => ({})),
      controlBrowser: vi.fn(async () => ({})),
      openBrowser: vi.fn(async () => ({})),
      resolveSecretRequest: vi.fn(async () => ({})),
      unlockVault: vi.fn(async () => ({})),
      lockVault: vi.fn(async () => ({})),
      syncVault: vi.fn(async () => ({})),
      revokeSecretLease: vi.fn(async () => ({})),
      getTranscript: vi.fn(async () => ({ start: 0n, entries: [] })),
      getProviderQuota: vi.fn(async () => ({ report: undefined })),
      watchConversations: vi.fn((_request: unknown, options: { signal: AbortSignal }) => {
        const stream = new ListStream(options.signal);
        rpc.lists.push(stream);
        return stream.iterate(() => listConversations());
      }),
      watchHost: vi.fn((_request: unknown, options: { signal: AbortSignal }) => {
        rpc.hosts.push(options.signal);
        return (async function* () {
          yield { update: { case: "mcp", value: { servers: rpc.mcp } } };
          await new Promise((resolve) => options.signal.addEventListener("abort", resolve));
        })();
      }),
      watchTaskOutput: vi.fn((_request: unknown, options: { signal: AbortSignal }) =>
        (async function* () {
          yield { chunks: [{ stream: 1, offset: 0n, text: "compiling\n" }, { stream: 2, offset: 10n, text: "warning: x\n" }], end: 21n, ended: false };
          await new Promise((resolve) => options.signal.addEventListener("abort", resolve));
        })(),
      ),
      watch: (
        request: { conversationId: string; transcriptCache?: TranscriptCursor[] },
        options: { signal: AbortSignal; onProgress?: () => void },
      ) => {
        const stream = new Stream(request.conversationId, options.signal, options.onProgress, request.transcriptCache);
        rpc.streams.push(stream);
        return stream.iterate();
      },
    },
    // Browser input goes only this way.
    binaryClient: { browserInput: vi.fn(async (_request: unknown) => ({})) },
  };
});
import App from "./App";
import { binaryClient, client } from "./lib/rpc";
import { decodeTranscriptCache, TranscriptLog } from "./lib/transcript-cache";
import { authenticationExpired } from "./lib/auth";
import { MOBILE_QUERY } from "./lib/layout";
import { transcriptStorage } from "./lib/transcript-storage";
import { providerKey } from "./lib/provider";

let root: Root;
let container: HTMLDivElement;
let frames: Map<number, FrameRequestCallback>;
const revoke = vi.fn();
const streams = () => rpc.streams as Stream[];
const live = () => streams().filter((s) => !s.signal.aborted && !s.error);

beforeEach(() => {
  anchors.length = 0;
});
beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  window.history.replaceState(null, "", "/");
  cachedRows.clear();
  vi.mocked(transcriptStorage.clear).mockClear();
  rpc.streams = [];
  rpc.lists = [];
  rpc.hosts = [];
  rpc.mcp = [];
  rpc.created = 0;
  vi.mocked(client.renameConversation).mockClear();
  vi.mocked(client.getTranscript).mockClear();
  vi.mocked(client.configure).mockReset();
  vi.mocked(client.listProviders).mockReset();
  vi.mocked(client.listProviders).mockResolvedValue({ providers: [] } as never);
  vi.mocked(client.getModelInfo).mockReset();
  vi.mocked(client.forkConversation).mockReset();
  vi.mocked(client.forkConversation).mockResolvedValue({ id: "fork-1", sourcePublication: 7n, recordCount: 11n } as never);
  vi.mocked(client.resolveSecretRequest).mockClear();
  vi.mocked(client.unlockVault).mockClear();
  vi.mocked(client.lockVault).mockClear();
  vi.mocked(client.syncVault).mockClear();
  vi.mocked(client.revokeSecretLease).mockClear();
  frames = new Map();
  let nextFrame = 0;
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  // The stylesheet's phone query, answered from the window's width.
  vi.stubGlobal("matchMedia", (query: string) => ({ matches: query === MOBILE_QUERY && window.innerWidth <= 850 }));
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  );
  vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => {
    frames.set(++nextFrame, callback);
    return nextFrame;
  });
  vi.stubGlobal("cancelAnimationFrame", (id: number) => frames.delete(id));
  revoke.mockClear();
  vi.stubGlobal(
    "URL",
    class extends URL {
      static createObjectURL = () => "blob:fixture";
      static revokeObjectURL = revoke;
    },
  );
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

const status = (name: string, extra: object = {}) => ({
  name,
  state: AgentState.IDLE,
  provider: { type: "mock", name: "default" },
  model: "mock-1",
  ...extra,
});

/** The live stream sends a snapshot of its conversation. */
async function snapshot(agents = [{ status: status("root") }], title = "", titleRevision = 0n) {
  await act(async () => {
    const [stream] = live();
    stream.push({
      case: "snapshot",
      value: { conversationId: stream.id, title, titleRevision, agents } as never,
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    const callbacks = [...frames.values()];
    frames.clear();
    for (const callback of callbacks) callback(0);
  });
}
const settle = () =>
  act(async () => new Promise((resolve) => setTimeout(resolve, 0)));
/** Waits, rendering, until `check` holds: imports take as long as they take. */
async function until(check: () => boolean, what: string) {
  const end = Date.now() + 5000;
  while (!check()) {
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await act(async () => new Promise((resolve) => setTimeout(resolve, 5)));
  }
}
const button = (text: string) =>
  [...container.querySelectorAll("button")].find((b) =>
    b.textContent?.includes(text),
  )!;
/** Renders the home page at `/` and starts a conversation from it. */
async function renderNew() {
  await act(async () => root.render(<App />));
  await settle();
  await act(async () => button("New conversation").click());
  await settle();
}

it("applies a non-default same-type provider from Watch through the picker into the Configure payload", async () => {
  const current = { type: "mock", name: "default" };
  const work = { type: "mock", name: "work" };
  const payloads: string[] = [];
  vi.mocked(client.listProviders).mockResolvedValue(create(ListProvidersResponseSchema, { providers: [
    { id: current, available: true },
    { id: work, available: true },
  ] }));
  vi.mocked(client.getModelInfo).mockImplementation(async request => create(GetModelInfoResponseSchema,
    request.provider?.name === "work"
      ? { defaultModel: "work-default", models: ["work-default", "work-selected"], efforts: ["medium", "high"], contextWindow: 99000n }
      : { defaultModel: "mock-1", models: ["mock-1"], efforts: ["low"], contextWindow: 11000n },
  ));
  vi.mocked(client.configure).mockImplementation(async request => {
    payloads.push(toJsonString(ConfigureRequestSchema, create(ConfigureRequestSchema, request)));
    return create(ConfigureResponseSchema);
  });
  Element.prototype.scrollIntoView = vi.fn();
  await renderNew();
  await snapshot([{ status: status("root", { provider: current, effort: "low" }) }]);
  const modelButton = container.querySelector<HTMLButtonElement>('.effort-button[aria-label="Model settings: mock-1, low reasoning"]')!;
  modelButton.focus();
  await act(async () => modelButton.click());
  const picker = document.querySelector<HTMLDivElement>('[aria-label="Model settings"]')!;
  // It grows from the model button, and has the focus while open.
  expect(anchors.at(-1)?.current).toBe(modelButton);
  expect(picker.contains(document.activeElement)).toBe(true);
  const groups = () => [...picker.querySelectorAll("[data-provider]")].map(group => group.getAttribute("data-provider"));
  expect(groups()).toEqual([providerKey(current), providerKey(work)]);
  const row = picker.querySelector(`[data-provider='${providerKey(work)}'] [title="work-selected"]`)!;
  await act(async () => (row as HTMLElement).click());
  const effort = [...picker.querySelectorAll<HTMLButtonElement>('[role="radio"]')].find(option => option.textContent === "high")!;
  await act(async () => effort.click());
  const apply = [...picker.querySelectorAll<HTMLButtonElement>("button")].find(option => option.textContent?.trim() === "Use model")!;
  expect(apply.disabled).toBe(false);
  await act(async () => apply.click());

  expect(client.configure).toHaveBeenCalledExactlyOnceWith({
    conversationId: "new-1", provider: expect.objectContaining(work), model: "work-selected", effort: "high",
  });
  expect(payloads.map(payload => JSON.parse(payload))).toEqual([{
    conversationId: "new-1", provider: work, model: "work-selected", effort: "high",
  }]);
  expect(document.querySelector('[aria-label="Model settings"]')).toBeNull();
  // Closed, the focus goes back to the model button; it opens and closes the
  // picker in turn.
  expect(document.activeElement).toBe(modelButton);
  await act(async () => modelButton.click());
  expect(document.querySelector('[aria-label="Model settings"]')).not.toBeNull();
  await act(async () => modelButton.click());
  expect(document.querySelector('[aria-label="Model settings"]')).toBeNull();
});

it.each([
  { level: Notice_Level.ERROR, surface: ".error-toast", role: "alert" },
  { level: Notice_Level.RETRY, surface: ".turn-notice", role: "status" },
])("keeps large $role diagnostics collapsed and preserves their full text", async ({ level, surface, role }) => {
  const summary = "Request failed: response stream ended early";
  const message = `${summary}\n\n${JSON.stringify({ events: Array.from({ length: 300 }, (_, i) => ({ index: i, payload: "x".repeat(200) })) }, null, 2)}\n`;
  await renderNew();
  await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
  await act(async () => {
    live()[0].push({
      case: "agent",
      value: { agent: "root", change: { case: "notice", value: { level, text: message } } } as never,
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    const callbacks = [...frames.values()];
    frames.clear();
    for (const callback of callbacks) callback(0);
  });

  const diagnostic = container.querySelector(".diagnostic-message")!;
  expect(diagnostic.parentElement?.matches(surface)).toBe(true);
  expect(diagnostic.parentElement?.getAttribute("role")).toBe(role);
  expect(diagnostic.querySelector(".diagnostic-summary")?.textContent).toBe(summary);
  const details = diagnostic.querySelector("details")!;
  expect(details.open).toBe(false);
  expect(details.querySelector("pre")?.textContent).toBe(message);
  await act(async () => details.querySelector("summary")!.click());
  expect(details.open).toBe(true);
  expect(details.querySelector("pre")?.textContent).toBe(message);

  if (level === Notice_Level.ERROR) {
    await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Dismiss error"]')!.click());
    expect(container.querySelector(".error-toast")).toBeNull();
    expect(container.querySelector(".diagnostic-message")).toBeNull();
  }
});

it("summarizes a restored last-turn failure while keeping its full diagnostic available", async () => {
  const message = "Request failed: response stream ended early\n\nReport:\n  request: fixture\n  detail: connection closed\n";
  await renderNew();
  await snapshot([{ status: status("root", { lastError: message }), transcript: [cachedMessage("Earlier reply")] }] as never);
  const notice = container.querySelector(".turn-error")!;
  expect(notice.getAttribute("role")).toBe("status");
  expect(notice.querySelector(".diagnostic-summary")?.textContent).toBe("Last turn failed: Request failed: response stream ended early");
  const details = notice.querySelector("details")!;
  expect(details.open).toBe(false);
  await act(async () => details.querySelector("summary")!.click());
  expect(details.open).toBe(true);
  expect(details.querySelector("pre")?.textContent).toBe(message);
});

it("puts the transcript scrolling policy on the scroll wrapper, not its content", async () => {
  await renderNew();
  await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
  const scroll = container.querySelector(".transcript-scroll");
  expect(scroll).not.toBeNull();
  expect(scroll?.firstElementChild).toBe(container.querySelector(".transcript"));
  expect(scroll?.parentElement).toBe(container.querySelector(".conversation"));
});

it("marks a commit card pushed when a later call's push sent it", async () => {
  const hash = "4f1c2ab9d0e17c3b5a8f6e2d1c0b9a8f7e6d5c4b";
  const commit = create(CommitSchema, { hash, branch: "main", subject: "Quiet commit", author: "Ada" });
  const call = (id: string, command: string, effects: Any[]) => [
    create(EntrySchema, { kind: { case: "toolCall", value: { id, name: "bash", args: JSON.stringify({ command }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id, output: "", presentationJson: JSON.stringify({ kind: "command", shell: { command }, output_lines: 0 }), effects } } }),
  ];
  await renderNew();
  await snapshot([{ status: status("root"), transcript: [
    ...call("c", "git commit -qm x", [packEffect(commit)]),
    ...call("p", "git push -q", [packEffect(create(PushSchema, { remote: "origin", branch: "main", from: "0".repeat(40), to: hash, commits: [hash] }))]),
  ] }] as never);
  // The blocks come from the entries, the pushed map from every block: the
  // commit's block is told where its commit went, the push's has no cards.
  const [committed, pushing] = [...container.querySelectorAll(".test-transcript")];
  expect(committed.getAttribute("data-pushed")).toBe("origin/main");
  expect(pushing.hasAttribute("data-pushed")).toBe(false);
});

it("watches a fresh conversation and keeps each chat's draft but not its attachments", async () => {
  localStorage.setItem("bruh-draft-new-1", "First chat draft");
  localStorage.setItem("bruh-draft-new-2", "Second chat draft");
  await renderNew();
  expect(live().map((s) => s.id)).toEqual(["new-1"]);
  expect(window.location.pathname).toBe("/c/new-1");
  await snapshot();
  const textarea = () =>
    container.querySelector<HTMLTextAreaElement>("textarea")!;
  expect(textarea().value).toBe("First chat draft");
  expect(container.querySelector('[aria-label="Attach images or files"]')?.getAttribute("title")).toContain("5 MB");
  const input = container.querySelector<HTMLInputElement>('input[type="file"]')!;
  await act(async () => {
    Object.defineProperty(input, "files", {
      value: [
        new File(["first chat only"], "first-only.txt", { type: "text/plain" }),
      ],
    });
    input.dispatchEvent(new Event("change", { bubbles: true }));
  });
  expect(container.querySelector(".draft-file-name")?.textContent).toContain(
    "first-only.txt",
  );
  await act(async () => button("New conversation").click());
  await settle();
  // Switching aborts the old stream; it stops nothing on the server.
  expect(live().map((s) => s.id)).toEqual(["new-2"]);
  expect(client.stop).not.toHaveBeenCalled();
  await snapshot();
  expect(container.querySelector(".draft-file")).toBeNull();
  expect(revoke).toHaveBeenCalledWith("blob:fixture");
  expect(textarea().value).toBe("Second chat draft");
});

it("keeps a fresh conversation's attachments when returning from the file picker reconnects", async () => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"], shouldAdvanceTime: true });
  try {
    await renderNew();
    await snapshot();
    expect(container.querySelector(".welcome")).not.toBeNull();
    const input = container.querySelector<HTMLInputElement>('input[type="file"]')!;
    await act(async () => {
      Object.defineProperty(input, "files", {
        value: [new File(["photo"], "photo.jpg", { type: "image/jpeg" })],
      });
      input.dispatchEvent(new Event("change", { bubbles: true }));
    });
    expect(container.querySelector(".draft-file-name")?.textContent).toContain("photo.jpg");
    // Back from the picker after long enough without a byte to probe the stream.
    await act(async () => {
      vi.advanceTimersByTime(16_000);
      window.dispatchEvent(new Event("focus"));
    });
    await settle();
    expect(streams()[0].signal.aborted).toBe(true);
    expect(container.querySelector(".welcome")).not.toBeNull();
    expect(container.querySelector(".draft-file-name")?.textContent).toContain("photo.jpg");
    await snapshot();
    expect(container.querySelector(".welcome")).not.toBeNull();
    expect(container.querySelector(".draft-file-name")?.textContent).toContain("photo.jpg");
  } finally {
    vi.useRealTimers();
  }
});

it("keeps a file attached while messages load once they arrive", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  expect(live().map((s) => s.id)).toEqual(["saved"]);
  expect(container.querySelector(".conversation-loading")).not.toBeNull();
  const input = container.querySelector<HTMLInputElement>('input[type="file"]')!;
  await act(async () => {
    Object.defineProperty(input, "files", {
      value: [new File(["photo"], "photo.jpg", { type: "image/jpeg" })],
    });
    input.dispatchEvent(new Event("change", { bubbles: true }));
  });
  await snapshot([{ status: status("root"), transcript: [cachedMessage("Restored answer")] }] as never);
  expect(container.querySelector(".test-transcript")?.textContent).toBe("Restored answer");
  expect(container.querySelector('input[type="file"]')).toBe(input);
  expect(container.querySelector(".draft-file-name")?.textContent).toContain("photo.jpg");
});

it.each([
  Code.FailedPrecondition,
  Code.PermissionDenied,
  Code.NotFound,
  Code.InvalidArgument,
  Code.Unimplemented,
  Code.DataLoss,
])("stops reconnecting after permanent Watch failure %s and retries only on request", async code => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"], shouldAdvanceTime: true });
  try {
    window.history.replaceState(null, "", "/c/saved");
    localStorage.setItem("bruh-draft-saved", "Continue");
    await act(async () => root.render(<App />));
    await settle();
    expect(live().map(stream => stream.id)).toEqual(["saved"]);
    const diagnostic = "Saved provider identity is invalid.\nExpected an object, found a string.";
    await act(async () => live()[0].fail(new ConnectError(diagnostic, code)));

    const failure = container.querySelector('.connection-banner[role="alert"]')!;
    expect(failure.querySelector(".diagnostic-summary")?.textContent).toContain(diagnostic.split("\n")[0]);
    expect(failure.querySelector(".diagnostic-details")?.textContent).toBe(diagnostic);
    expect(container.querySelector(".connection-status")?.textContent).toBe("Open failed");
    expect(container.textContent).not.toContain("Reconnecting…");
    expect(container.querySelector(".conversation-loading")).toBeNull();
    expect(container.querySelector<HTMLButtonElement>(".send-button")?.disabled).toBe(true);
    expect(container.querySelector<HTMLButtonElement>('[aria-label="Fork conversation"]')?.disabled).toBe(true);
    expect(container.querySelector<HTMLTextAreaElement>("textarea")?.value).toBe("Continue");
    expect(window.location.pathname).toBe("/c/saved");
    expect(rpc.created).toBe(0);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
      window.dispatchEvent(new Event("online"));
      window.dispatchEvent(new Event("focus"));
    });
    await settle();
    expect(streams().map(stream => stream.id)).toEqual(["saved"]);
    expect(container.querySelector(".connection-status")?.textContent).toBe("Open failed");

    await act(async () => button("Retry").click());
    await settle();
    expect(live().map(stream => stream.id)).toEqual(["saved"]);
    expect(streams()).toHaveLength(2);
    expect(container.querySelector('.connection-banner[role="alert"]')).toBeNull();
    expect(container.querySelector(".conversation-loading")).not.toBeNull();
    await snapshot();
    expect(container.querySelector(".connection-status")?.textContent).toBe("Connected");
    expect(container.querySelector<HTMLButtonElement>(".send-button")?.disabled).toBe(false);
    expect(window.location.pathname).toBe("/c/saved");
    expect(rpc.created).toBe(0);
  } finally {
    vi.useRealTimers();
  }
});

it("shows a conversation another bruh session is writing as in use, and opens it once that lets go", async () => {
  window.history.replaceState(null, "", "/c/held");
  await act(async () => root.render(<App />));
  await settle();
  expect(live().map((s) => s.id)).toEqual(["held"]);
  await act(async () => {
    live()[0].fail(new ConnectError("open elsewhere", Code.Aborted));
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  expect(container.querySelector(".in-use-notice")?.textContent).toContain(
    "Open in another bruh session",
  );
  expect(container.querySelector(".connection-status")?.textContent).toBe(
    "In use elsewhere",
  );
  expect(container.querySelector(".conversation-loading")).toBeNull();
  // Neither a new conversation to type into, nor a lost connection.
  expect(container.querySelector("textarea")).toBeNull();
  expect(container.querySelector(".welcome")).toBeNull();
  expect(container.querySelector(".connection-banner")).toBeNull();
  expect(container.querySelector(".error-toast")).toBeNull();
  expect(window.location.pathname).toBe("/c/held");
  // Looking again finds it free.
  await act(async () => button("Check now").click());
  await settle();
  expect(live().map((s) => s.id)).toEqual(["held"]);
  await snapshot();
  expect(container.querySelector(".in-use-notice")).toBeNull();
  expect(container.querySelector(".connection-status")?.textContent).toBe(
    "Connected",
  );
  expect(container.querySelector("textarea")).not.toBeNull();
});

it("opens the conversation its link names, keeps the address on the open one, and goes back and forward", async () => {
  window.history.replaceState(null, "", "/c/saved");
  window.history.replaceState(null, "", "/c/linked");
  vi.mocked(client.listConversations).mockResolvedValue({ conversations: [
    { id: "linked", title: "Linked conversation", model: "mock-1", activity: 2n, revision: 0n, cwd: "/fixture" },
    { id: "other", title: "Other conversation", model: "mock-1", activity: 1n, revision: 0n, cwd: "/fixture" },
  ] } as never);
  try {
    await act(async () => root.render(<App />));
    await settle();
    // The link wins over the tab's last conversation, and nothing is created.
    expect(live().map((s) => s.id)).toEqual(["linked"]);
    expect(rpc.created).toBe(0);
    expect(window.location.pathname).toBe("/c/linked");
    await snapshot();
    const entries = window.history.length;
    await act(async () => button("Other conversation").click());
    await settle();
    expect(live().map((s) => s.id)).toEqual(["other"]);
    expect(window.location.pathname).toBe("/c/other");
    expect(window.history.length).toBe(entries + 1);
    await snapshot();
    await act(async () => window.history.back());
    await until(() => live()[0]?.id === "linked", "Back to open the linked conversation");
    expect(window.location.pathname).toBe("/c/linked");
    expect(live().map((s) => s.id)).toEqual(["linked"]);
    await snapshot();
    await act(async () => window.history.forward());
    await until(() => live()[0]?.id === "other", "Forward to open the other conversation");
    expect(window.location.pathname).toBe("/c/other");
    await snapshot();
    await act(async () => button("New conversation").click());
    await settle();
    expect(live().map((s) => s.id)).toEqual(["new-1"]);
    expect(window.location.pathname).toBe("/c/new-1");
  } finally {
    vi.mocked(client.listConversations).mockResolvedValue({ conversations: [] } as never);
  }
});

it("shows the host at a bare address, opens a project's page from it, and goes back home", async () => {
  vi.mocked(client.listConversations).mockResolvedValue({ conversations: [
    { id: "a", title: "Tune the reader", model: "m", activity: 2n, revision: 1n, cwd: "/p/demo-db" },
    { id: "b", title: "Web UI colours", model: "m", activity: 1n, revision: 1n, cwd: "/p/bruh" },
  ] } as never);
  rpc.mcp = [{ id: "files", generation: 1n, tools: 3, transport: "stdio", state: McpServerState.READY }];
  try {
    const entries = window.history.length;
    await act(async () => root.render(<App />));
    await settle();
    // The home page opens no conversation and creates none.
    expect(live()).toEqual([]);
    expect(rpc.created).toBe(0);
    expect(window.location.pathname).toBe("/");
    expect(window.history.length).toBe(entries);
    expect(container.querySelector("textarea")).toBeNull();
    const home = container.querySelector(".home-page")!;
    expect(home.querySelector('[aria-label="Providers"]')).not.toBeNull();
    expect(home.querySelector('[aria-label="MCP servers"]')?.textContent).toContain("files");
    expect(rpc.hosts.filter((s) => !s.aborted)).toHaveLength(1);
    const boards = [...home.querySelectorAll<HTMLButtonElement>(".board-head")];
    expect(boards.map((b) => b.querySelector("strong")?.textContent)).toEqual(["bruh", "demo-db", "fixture"]);
    // A project's page: a new conversation there, with its others below.
    await act(async () => boards.find((b) => b.title === "/p/demo-db")!.click());
    await settle();
    expect(client.createConversation).toHaveBeenLastCalledWith({ cwd: "/p/demo-db" });
    expect(live().map((s) => s.id)).toEqual(["new-1"]);
    expect(window.location.pathname).toBe("/c/new-1");
    expect(window.history.length).toBe(entries + 1);
    expect(rpc.hosts.filter((s) => !s.aborted)).toHaveLength(0);
    await snapshot([{ status: status("root", { cwd: "/p/demo-db" }) }]);
    expect(container.querySelector(".home-status")).toBeNull();
    expect(container.querySelector("textarea")).not.toBeNull();
    const page = container.querySelector('[aria-label="Conversations in demo-db"]')!;
    expect([...page.querySelectorAll(".recent-title")].map((t) => t.textContent)).toEqual(["Tune the reader"]);
    // Back is home again, with the servers it had.
    await act(async () => window.history.back());
    await until(() => live().length === 0, "Back to close the conversation");
    expect(window.location.pathname).toBe("/");
    expect(container.querySelector(".home-page [aria-label='MCP servers']")?.textContent).toContain("files");
    // So is the wordmark.
    await act(async () => window.history.forward());
    await until(() => live()[0]?.id === "new-1", "Forward to open the project's page");
    await act(async () => container.querySelector<HTMLButtonElement>('.wordmark[title="Home"]')!.click());
    await settle();
    expect(live()).toEqual([]);
    expect(window.location.pathname).toBe("/");
    expect(container.querySelector(".home-page")).not.toBeNull();
  } finally {
    vi.mocked(client.listConversations).mockResolvedValue({ conversations: [] } as never);
  }
});

it("offers a new conversation in the home page's top bar once the sidebar is hidden, in the project last picked", async () => {
  vi.mocked(client.listConversations).mockResolvedValue({ conversations: [
    { id: "a", title: "Tune the reader", model: "m", activity: 2n, revision: 1n, cwd: "/p/demo-db" },
  ] } as never);
  try {
    await act(async () => root.render(<App />));
    await settle();
    // The sidebar has its own button; the page adds none beside it.
    expect(container.querySelector(".home-new-chat")).toBeNull();
    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='Collapse sidebar']")!.click());
    expect(container.querySelector(".home-new-chat")?.textContent).toBe("New conversation");
    // A project's page is that project's new conversation, headed by its name and place.
    await act(async () => container.querySelector<HTMLButtonElement>('.board-head[title="/p/demo-db"]')!.click());
    await settle();
    expect(client.createConversation).toHaveBeenLastCalledWith({ cwd: "/p/demo-db" });
    await snapshot([{ status: status("root", { cwd: "/p/demo-db" }) }]);
    expect(container.querySelector(".project-hero h1")?.textContent).toBe("demo-db");
    expect(container.querySelector(".project-hero .hero-path")?.getAttribute("title")).toBe("/p/demo-db");
    // Back at home, the same project is still the one a new conversation starts in.
    await act(async () => window.history.back());
    await until(() => live().length === 0, "Back to close the conversation");
    const start = container.querySelector<HTMLButtonElement>(".home-new-chat")!;
    expect(start.textContent).toBe("New conversation in demo-db");
    await act(async () => start.click());
    await settle();
    expect(client.createConversation).toHaveBeenLastCalledWith({ cwd: "/p/demo-db" });
    expect(live().map((s) => s.id)).toEqual(["new-2"]);
  } finally {
    vi.mocked(client.listConversations).mockResolvedValue({ conversations: [] } as never);
  }
});

it("opens in the dark theme where the LCARS look, now gone, was saved", async () => {
  localStorage.setItem("bruh-theme", "lcars");
  await act(async () => root.render(<App />));
  await settle();
  expect(document.documentElement.classList.contains("dark")).toBe(true);
  expect(document.documentElement.classList.contains("lcars")).toBe(false);
  expect(localStorage.getItem("bruh-theme")).toBe("dark");
  expect(container.querySelector(".app-layout")).not.toBeNull();
  const items = [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')].map((item) => item.textContent);
  expect(items.some((text) => text?.includes("LCARS"))).toBe(false);
});

function offerSetup() {
  const id = { type: "detected", name: "default" };
  vi.mocked(client.getProviderSetup).mockResolvedValue(create(GetProviderSetupResponseSchema, { providers: [
    { id, label: "Detected", heading: "Ready", found: "running, 1 model", ready: true, address: "http://127.0.0.1:11434/v1" },
    { id: { type: "missing", name: "default" }, label: "Missing", heading: "API key", takesKey: true },
  ] }));
  vi.mocked(client.saveProviderSetup).mockResolvedValue(create(SaveProviderSetupResponseSchema, {
    result: { case: "saved", value: { model: "m1" } },
  }));
}

it("replaces projects only on first run and accepts a detected server only on confirmation", async () => {
  offerSetup();
  const id = { type: "missing", name: "default" };
  vi.mocked(client.listProviders).mockResolvedValue(create(ListProvidersResponseSchema, {
    firstRun: true, defaultProvider: id, providers: [{ id, available: false }],
  }));
  await act(async () => root.render(<App />));
  await settle();
  expect(container.textContent).not.toContain("Your projects");
  expect(document.activeElement).toBe(button("Detected"));
  expect(live()).toEqual([]);
  await act(async () => button("Detected").click());
  await settle();
  expect(live().map((s) => s.id)).toEqual(["new-1"]);
  const provider = { type: "detected", name: "default" };
  await snapshot([{ status: status("root", { provider, model: "m1" }) }]);
  expect(container.textContent).toContain("Detected · m1");
  await snapshot([{ status: status("root", { provider: { ...provider, name: "work" }, model: "other" }) }]);
  expect(container.textContent).not.toContain("Change in Model settings");
});

it.each([false, true])("deliberate setup saves without creating a conversation (first run: %s)", async (firstRun) => {
  offerSetup();
  vi.mocked(client.listProviders).mockResolvedValue(create(ListProvidersResponseSchema, {
    defaultProvider: { type: "missing", name: "default" }, firstRun,
  }));
  await act(async () => root.render(<App />));
  await settle();
  expect(!!container.querySelector(".setup-first")).toBe(firstRun);
  await act(async () => button("Set up").click());
  const choose = document.querySelector<HTMLButtonElement>('[role="dialog"] .setup-provider')!;
  expect(document.activeElement).toBe(choose);
  const missing = document.querySelectorAll<HTMLButtonElement>('[role="dialog"] .setup-provider')[1];
  await act(async () => missing.click());
  const input = document.querySelector<HTMLInputElement>('[role="dialog"] input[type="password"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, "sentinel-key");
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => input.form!.requestSubmit());
  await settle();
  expect(vi.mocked(client.saveProviderSetup).mock.lastCall?.[0]).toMatchObject({
    provider: { type: "missing", name: "default" }, key: "sentinel-key", select: true,
  });
  expect(JSON.stringify([localStorage, sessionStorage])).not.toContain("sentinel-key");
  expect(document.querySelector('[role="dialog"]')).toBeNull();
  expect(client.listProviders).toHaveBeenCalledTimes(2);
  expect(container.textContent).toContain("Your projects");
  expect(live()).toEqual([]);
});

it("retries an unchosen first-run refusal once in the same project and shows its actual model", async () => {
  offerSetup();
  const cwd = "/p/start";
  const provider = { type: "missing", name: "default" };
  vi.mocked(client.listConversations).mockResolvedValueOnce({ conversations: [
    { id: "old", title: "Earlier work", model: "m", activity: 2n, revision: 1n, cwd },
  ] } as never);
  vi.mocked(client.listProviders).mockResolvedValue(create(ListProvidersResponseSchema, {
    firstRun: true, defaultProvider: provider, providers: [{ id: provider, available: false }],
  }));
  const attempt = vi.mocked(client.createConversation).mockClear().mockRejectedValueOnce(
    new ConnectError("No key", Code.FailedPrecondition, undefined, [
      { desc: ProviderNotReadySchema, value: create(ProviderNotReadySchema, { provider }) },
    ]),
  );
  await act(async () => root.render(<App />));
  await settle();
  await act(async () => container.querySelector<HTMLButtonElement>(`.board-head[title="${cwd}"]`)!.click());
  await settle();
  await act(async () => document.querySelector<HTMLButtonElement>('[role="dialog"] .setup-provider')!.click());
  await settle();
  expect(vi.mocked(client.saveProviderSetup).mock.lastCall?.[0]).toMatchObject({
    provider: { type: "detected", name: "default" }, select: true,
  });
  expect(attempt.mock.calls).toEqual([[{ cwd }], [{ cwd }]]);
  expect(live().map((s) => s.id)).toEqual(["new-1"]);
  await snapshot([{ status: status("root", { cwd, provider: { type: "detected", name: "default" }, model: "saved-model" }) }]);
  const dismiss = container.querySelector<HTMLButtonElement>('[aria-label="Dismiss setup notice"]')!;
  expect(dismiss.parentElement?.textContent).toContain("Detected · saved-model");
  await act(async () => dismiss.click());
  expect(container.textContent).not.toContain("Change in Model settings");
});

it.each(["chosen", "unavailable", "other ready", "old host", "list failed"])(
  "keeps projects and shows the original refusal instead of setup: %s", async (scenario) => {
    const provider = { type: "missing", name: "default" };
    const list = vi.mocked(client.listProviders);
    if (scenario === "list failed") list.mockRejectedValue(new Error("offline"));
    else if (scenario !== "old host") list.mockResolvedValue(create(ListProvidersResponseSchema, {
      defaultProvider: provider, firstRun: false, providers: [
        { id: provider, available: false },
        { id: { type: "other", name: "default" }, available: scenario === "other ready" },
      ],
    }));
    vi.mocked(client.getProviderSetup).mockClear();
    vi.mocked(client.createConversation).mockRejectedValueOnce(
      new ConnectError("No key", Code.FailedPrecondition, undefined, [
        { desc: ProviderNotReadySchema, value: create(ProviderNotReadySchema, { provider, chosen: scenario === "chosen" }) },
      ]),
    );
    await renderNew();
    expect(container.textContent).toContain("Your projects");
    expect(container.textContent).toContain("No key");
    expect(container.textContent).toContain("Providers → Set up");
    expect(client.getProviderSetup).not.toHaveBeenCalled();
    expect(list).toHaveBeenCalledTimes(scenario === "chosen" ? 1 : 2);
    expect(document.querySelector('[role="dialog"]')).toBeNull();
  },
);

it.each(["denied", "failed"])("does not reuse Home's first-run permission after a %s recheck", async (result) => {
  offerSetup();
  vi.mocked(client.getProviderSetup).mockClear();
  const list = vi.mocked(client.listProviders).mockResolvedValueOnce(create(ListProvidersResponseSchema, { firstRun: true }));
  if (result === "denied") list.mockResolvedValueOnce(create(ListProvidersResponseSchema, { firstRun: false }));
  else list.mockRejectedValueOnce(new Error("offline"));
  const provider = { type: "missing", name: "default" };
  vi.mocked(client.createConversation).mockRejectedValueOnce(
    new ConnectError("No key", Code.FailedPrecondition, undefined, [
      { desc: ProviderNotReadySchema, value: create(ProviderNotReadySchema, { provider }) },
    ]),
  );
  await renderNew();
  expect(client.getProviderSetup).toHaveBeenCalledTimes(1);
  expect(container.textContent).toContain("Your projects");
  expect(container.textContent).toContain("Providers → Set up");
  expect(document.querySelector('[role="dialog"]')).toBeNull();
});

it("does not open a save-only dialog while checking a creation refusal", async () => {
  offerSetup();
  const provider = { type: "missing", name: "default" };
  let approve!: () => void;
  vi.mocked(client.listProviders).mockResolvedValueOnce(create(ListProvidersResponseSchema))
    .mockImplementationOnce(() => new Promise((resolve) => {
      approve = () => resolve(create(ListProvidersResponseSchema, { firstRun: true }));
    }));
  vi.mocked(client.createConversation).mockRejectedValueOnce(
    new ConnectError("No key", Code.FailedPrecondition, undefined, [
      { desc: ProviderNotReadySchema, value: create(ProviderNotReadySchema, { provider }) },
    ]),
  );
  await renderNew();
  expect(button("Set up")).toBeUndefined();
  await act(async () => approve());
  expect(document.querySelector('[role="dialog"] .setup-provider')).not.toBeNull();
  expect(button("Set up")).toBeDefined();
});

it("does not reopen setup if the first-run retry fails", async () => {
  offerSetup();
  const provider = { type: "missing", name: "default" };
  const failure = new ConnectError("No key", Code.FailedPrecondition, undefined, [
    { desc: ProviderNotReadySchema, value: create(ProviderNotReadySchema, { provider }) },
  ]);
  vi.mocked(client.listConversations).mockResolvedValueOnce({ conversations: [
    { id: "old", title: "Earlier work", model: "m", activity: 2n, revision: 1n, cwd: "/p/start" },
  ] } as never);
  vi.mocked(client.listProviders).mockResolvedValue(create(ListProvidersResponseSchema, { firstRun: true }));
  const attempt = vi.mocked(client.createConversation).mockClear().mockRejectedValueOnce(failure).mockRejectedValueOnce(failure);
  await renderNew();
  await act(async () => document.querySelector<HTMLButtonElement>('[role="dialog"] .setup-provider')!.click());
  await settle();
  expect(attempt.mock.calls).toEqual([[{ cwd: "" }], [{ cwd: "" }]]);
  expect(document.querySelector('[role="dialog"]')).toBeNull();
  expect(document.body.textContent).toContain("No key");
  expect(document.body.textContent).toContain("Providers → Set up");
  expect(client.listProviders).toHaveBeenCalledTimes(3); // Home, refusal and post-save refresh.
});

it("says on the home page why a new conversation could not start, and stays there", async () => {
  vi.mocked(client.createConversation).mockRejectedValueOnce(
    new ConnectError("anthropic: not signed in", Code.FailedPrecondition),
  );
  await act(async () => root.render(<App />));
  await settle();
  await act(async () => button("New conversation").click());
  await settle();
  expect(live()).toEqual([]);
  expect(window.location.pathname).toBe("/");
  expect(container.querySelector('.home-panel [role="alert"]')?.textContent).toContain("anthropic: not signed in");
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Dismiss error"]')!.click());
  expect(container.querySelector('.home-panel [role="alert"]')).toBeNull();
});

it("starts afresh in its place, without a history entry, when a conversation this tab started was forgotten by a restart", async () => {
  await renderNew();
  expect(live().map((s) => s.id)).toEqual(["new-1"]);
  expect(window.location.pathname).toBe("/c/new-1");
  // Reloaded after the server restarted: new-1 was never written.
  await act(async () => root.unmount());
  root = createRoot(container);
  await act(async () => root.render(<App />));
  await settle();
  const entries = window.history.length;
  await act(async () => live()[0].fail(new ConnectError("no conversation `new-1`", Code.NotFound)));
  await settle();
  expect(live().map((s) => s.id)).toEqual(["new-2"]);
  expect(window.location.pathname).toBe("/c/new-2");
  expect(window.history.length).toBe(entries);
  expect(container.querySelector('.connection-banner[role="alert"]')).toBeNull();
});

it("keeps deliberate setup save-only when Back reaches a forgotten conversation", async () => {
  offerSetup();
  await renderNew();
  await act(async () => container.querySelector<HTMLButtonElement>('.wordmark[title="Home"]')!.click());
  await settle();
  await act(async () => button("Set up").click());
  const choose = document.querySelector<HTMLButtonElement>('[role="dialog"] .setup-provider')!;
  await act(async () => window.history.back());
  await until(() => live()[0]?.id === "new-1", "Back to open the forgotten conversation");
  const provider = { type: "missing", name: "default" };
  vi.mocked(client.listProviders).mockResolvedValue(create(ListProvidersResponseSchema, { firstRun: true }));
  const attempt = vi.mocked(client.createConversation).mockClear().mockRejectedValueOnce(
    new ConnectError("No key", Code.FailedPrecondition, undefined, [
      { desc: ProviderNotReadySchema, value: create(ProviderNotReadySchema, { provider }) },
    ]),
  );
  await act(async () => live()[0].fail(new ConnectError("no conversation `new-1`", Code.NotFound)));
  await settle();
  expect(window.location.pathname).toBe("/");
  expect(document.querySelector('[role="dialog"] .setup-provider')).toBe(choose);
  await act(async () => choose.click());
  await settle();
  expect(document.querySelector('[role="dialog"]')).toBeNull();
  expect(attempt).toHaveBeenCalledTimes(1);
  expect(live()).toEqual([]);
});

it("reports a failed replacement after restart instead of opening setup on a configured host", async () => {
  await renderNew();
  const provider = { type: "missing", name: "default" };
  vi.mocked(client.listProviders).mockResolvedValue(create(ListProvidersResponseSchema, { firstRun: false }));
  vi.mocked(client.createConversation).mockRejectedValueOnce(
    new ConnectError("No key", Code.FailedPrecondition, undefined, [
      { desc: ProviderNotReadySchema, value: create(ProviderNotReadySchema, { provider }) },
    ]),
  );
  await act(async () => live()[0].fail(new ConnectError("no conversation `new-1`", Code.NotFound)));
  await settle();
  expect(window.location.pathname).toBe("/");
  expect(document.querySelector('[role="dialog"]')).toBeNull();
  expect(container.querySelector('.home-panel [role="alert"]')?.textContent).toContain("No key");
});

it("shows a link to a missing conversation as failed in place and creates none", async () => {
  window.history.replaceState(null, "", "/c/gone");
  await act(async () => root.render(<App />));
  await settle();
  expect(live().map((s) => s.id)).toEqual(["gone"]);
  await act(async () => live()[0].fail(new ConnectError("no conversation `gone`", Code.NotFound)));
  await settle();
  expect(container.querySelector(".connection-status")?.textContent).toBe("Open failed");
  expect(container.querySelector('.connection-banner[role="alert"]')?.textContent).toContain("no conversation `gone`");
  expect(window.location.pathname).toBe("/c/gone");
  expect(rpc.created).toBe(0);
});

it("labels turn time separately from the active tool's time in both panel densities", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  const activity = { tool: "bash", args: '{"command":"cargo test"}' };
  const call = (id: string, age: number) => create(EntrySchema, { kind: { case: "toolCall", value: {
    id, name: activity.tool, args: activity.args, startedAtMs: BigInt(Date.now() - age),
  } } });
  const show = (id?: string, parallel = false) => snapshot([{
    status: status("root", { state: AgentState.RUNNING, turnElapsedMs: 61_220_000n, activity: { ...activity, id } }),
    transcript: [call("current", 423_000), ...(parallel ? [call("other", 8_000)] : [])],
  }] as never);
  vi.useFakeTimers({ toFake: ["Date", "performance"] });
  try {
    await show("current", true);
    const row = () => container.querySelector<HTMLButtonElement>(".sp-agent-main")!;
    expect(row().querySelector(".sp-right")?.textContent).toBe("tool 7m 03s");
    expect(row().title).toContain("turn 17h 00m");
    await act(async () => container.querySelector<HTMLButtonElement>('[title="2 lines per agent"]')!.click());
    await show();
    expect(row().querySelector(".sp-right")?.textContent).toBe("turn 17h 00m");
    expect(row().querySelector(".sp-agent-second")?.textContent).toContain("tool 7m 03s");
    await show(undefined, true);
    expect(row().textContent).not.toContain("tool ");
    await show("missing");
    expect(row().textContent).not.toContain("tool ");
  } finally {
    vi.useRealTimers();
  }
});

it("lists agents, switches the transcript to one, and sends to it while it runs", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  expect(live().map((s) => s.id)).toEqual(["saved"]);
  await snapshot([
    { status: status("root") },
    {
      status: status("lead", {
        parent: "root",
        depth: 1,
        state: AgentState.RUNNING,
        activity: { tool: "bash", args: '{"command":"cargo test"}' },
      }),
    },
    { status: status("scout", { parent: "root", depth: 1, lastError: "rate limited" }) },
  ]);
  const row = container.querySelector(".sp-tree")!;
  expect(
    row.querySelector('[aria-label^="Last turn failed"]')?.getAttribute("aria-label"),
  ).toBe("Last turn failed: rate limited");
  expect(row.textContent).toContain("lead");
  expect(row.textContent).toContain("bash · cargo test");
  expect(row.querySelectorAll(".sp-model-name")[1].textContent).toBe(status("lead").model);
  await act(async () => row.querySelectorAll<HTMLButtonElement>(".sp-agent-main")[1].click());
  // The agents panel says whom input goes to; the header does not repeat it.
  expect(row.querySelectorAll(".sp-agent-main")[1].getAttribute("aria-current")).toBe("true");
  expect(container.querySelector(".talking-to")).toBeNull();
  const textarea = container.querySelector<HTMLTextAreaElement>("textarea")!;
  expect(textarea.disabled).toBe(false);
  expect(container.querySelector('[aria-label="Stop response"]')).not.toBeNull();
  await act(async () => {
    const set = Object.getOwnPropertyDescriptor(
      HTMLTextAreaElement.prototype,
      "value",
    )!.set!;
    set.call(textarea, "and also this");
    textarea.dispatchEvent(new Event("input", { bubbles: true }));
  });
  textarea.focus();
  await act(async () => {
    textarea.form!.requestSubmit();
    // While it sends, the box stays focused: read-only, never disabled.
    expect(textarea.disabled).toBe(false);
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  // Sending leaves the caret where it was, ready for the next message.
  expect(document.activeElement).toBe(
    container.querySelector("textarea"),
  );
  expect(client.send).toHaveBeenCalledWith({
    conversationId: "saved",
    agent: "lead",
    text: "and also this",
    attachmentIds: [],
  });
});

it("picks a project from its tile: a new conversation there, and only its conversations listed", async () => {
  vi.mocked(client.listConversations).mockResolvedValue({
    conversations: [
      { id: "a", title: "Tune the reader", model: "m", activity: 2n, revision: 1n, cwd: "/p/demo-db" },
      { id: "b", title: "Web UI colours", model: "m", activity: 1n, revision: 1n, cwd: "/p/bruh" },
    ],
  } as never);
  try {
    await act(async () => root.render(<App />));
    await settle();
    const titles = () =>
      [...container.querySelectorAll(".chat-list .chat-title")].map(
        (t) => t.textContent,
      );
    expect(titles()).toEqual(["Tune the reader", "Web UI colours"]);
    // Every project has a tile, the server's own directory included.
    const tiles = [...container.querySelectorAll<HTMLButtonElement>(".tile")];
    expect(tiles.map((t) => t.querySelector("span")?.textContent)).toEqual([
      "All",
      "bruh",
      "demo-db",
      "fixture",
    ]);
    await act(async () => tiles.find((t) => t.title === "/p/demo-db")!.click());
    await settle();
    expect(client.createConversation).toHaveBeenLastCalledWith({
      cwd: "/p/demo-db",
    });
    expect(live().map((s) => s.id)).toEqual(["new-1"]);
    expect(localStorage.getItem("bruh-project")).toBe("/p/demo-db");
    // The list stays global until asked to show only this project.
    expect(titles()).toEqual(["Tune the reader", "Web UI colours"]);
    const only = container.querySelector<HTMLInputElement>(".only-project input")!;
    expect(container.querySelector(".only-project b")?.textContent).toBe("demo-db");
    await act(async () => only.click());
    expect(titles()).toEqual(["Tune the reader"]);
    expect(localStorage.getItem("bruh-only-project")).toBe("1");
    expect(container.querySelector<HTMLInputElement>('[aria-label="Search conversations"]')?.placeholder).toBe("Search demo-db");
    await act(async () => only.click());
    expect(titles()).toEqual(["Tune the reader", "Web UI colours"]);
    expect(localStorage.getItem("bruh-only-project")).toBeNull();
    expect(button("New conversation").textContent).toContain("in demo-db");
    // A new conversation goes where the picked project is.
    await act(async () => button("New conversation").click());
    await settle();
    expect(client.createConversation).toHaveBeenLastCalledWith({
      cwd: "/p/demo-db",
    });
  } finally {
    vi.mocked(client.listConversations).mockResolvedValue({
      conversations: [],
    } as never);
  }
});

it("uses snapshot and live title revisions for sidebar rename despite older list replies", async () => {
  window.history.replaceState(null, "", "/c/saved");
  vi.mocked(client.listConversations).mockResolvedValue({ conversations: [{ id: "saved", title: "Stale list label", revision: 1n, model: "mock", cwd: "/fixture", activity: 1n }] } as never);
  try {
    await act(async () => root.render(<App />));
    await settle();
    await snapshot(undefined, "Named before Watch", 7n);
    expect(container.querySelector(".chat-title")?.textContent).toBe("Named before Watch");
    await act(async () => {
      live()[0].push({ case: "title", value: { title: "Useful refinement", revision: 8n } as never });
      await new Promise((resolve) => setTimeout(resolve, 0));
      const callbacks = [...frames.values()]; frames.clear(); for (const callback of callbacks) callback(0);
    });
    expect(container.querySelector(".chat-title")?.textContent).toBe("Useful refinement");
    const options = container.querySelector<HTMLButtonElement>('[aria-label="Options for Useful refinement"]')!;
    await act(async () => options.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    const rename = [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')].find((item) => item.textContent?.includes("Rename conversation"))!;
    await act(async () => rename.click());
    expect(document.querySelector('[role="dialog"] [data-slot="dialog-title"]')?.textContent).toBe("Rename conversation");
    const save = [...document.querySelectorAll<HTMLButtonElement>('[role="dialog"] button')].find((button) => button.textContent?.includes("Save name"))!;
    await act(async () => save.click());
    expect(client.renameConversation).toHaveBeenCalledWith({ id: "saved", title: "Useful refinement", revision: 8n });
  } finally { vi.mocked(client.listConversations).mockResolvedValue({ conversations: [] } as never); }
});

const lists = () => rpc.lists as ListStream[];
const listTitles = () => [...container.querySelectorAll(".chat-list .chat-title")].map((node) => node.textContent);
const summary = (id: string, title: string, activity: bigint, revision = 1n) =>
  ({ id, title, revision, model: "mock", cwd: "/fixture", activity });

it("shows a loading status, not a zero count, until the first conversation list arrives", async () => {
  let release!: () => void;
  vi.mocked(client.listConversations).mockImplementationOnce(() =>
    new Promise(resolve => { release = () => resolve({ conversations: [] } as never); }),
  );
  await act(async () => root.render(<App />));
  const list = sidebarEl().querySelector(".chat-list")!;
  const count = sidebarEl().querySelector(":scope > .history-heading .count")!;
  expect(list.getAttribute("aria-busy")).toBe("true");
  expect(list.querySelector('[role="status"]')?.textContent).toBe("Loading conversations…");
  expect(count.textContent).toBe("");

  await act(async () => release());
  expect(list.getAttribute("aria-busy")).toBe("false");
  expect(list.querySelector(".history-empty")?.textContent).toBe("No conversations");
  expect(count.textContent).toBe("0");
});

it("can widen an empty project search, announce matches and clear the search", async () => {
  vi.mocked(client.listConversations).mockResolvedValueOnce({ conversations: [
    summary("a", "First", 2n), { ...summary("b", "Second", 1n), cwd: "/other" },
  ] } as never);
  await act(async () => root.render(<App />));
  const only = sidebarEl().querySelector<HTMLInputElement>(".only-project input")!;
  const status = sidebarEl().querySelector('.sr-only[role="status"]')!;
  await act(async () => only.click());
  await typeInto(searchBox(), "second");
  expect(sidebarEl().querySelector(".history-empty p")?.textContent).toBe("No matching conversations in fixture");
  expect(status.textContent).toBe("0 matching conversations");
  await act(async () => button("Search all projects").click());
  expect(only.checked).toBe(false);
  expect(searchBox().value).toBe("second");
  expect(listTitles()).toEqual(["Second"]);
  expect(status.textContent).toBe("1 matching conversation");

  await typeInto(searchBox(), "missing");
  expect(sidebarEl().querySelector(".history-empty p")?.textContent).toBe("No matching conversations");
  await act(async () => button("Clear search").click());
  expect(searchBox().value).toBe("");
  expect(document.activeElement).toBe(searchBox());
  expect(status.textContent).toBe("");
  expect(listTitles()).toEqual(["First", "Second"]);
});

it("streams the conversation list: changes and removals in place, a fresh list after reconnecting", async () => {
  window.history.replaceState(null, "", "/c/saved");
  vi.mocked(client.listConversations).mockResolvedValue({ conversations: [
    summary("a", "First", 2n), summary("b", "Second", 1n),
  ] } as never);
  try {
    await act(async () => root.render(<App />));
    await settle();
    await snapshot();
    expect(listTitles()).toEqual(["First", "Second"]);
    await act(async () => lists()[0].push({ case: "changed", value: {
      upserted: [summary("b", "Second, renamed", 3n, 2n), summary("c", "Third", 0n)], removed: [],
    } }));
    await settle();
    expect(listTitles()).toEqual(["Second, renamed", "First", "Third"]);
    await act(async () => lists()[0].push({ case: "changed", value: { upserted: [], removed: ["a"] } }));
    await settle();
    expect(listTitles()).toEqual(["Second, renamed", "Third"]);
    // A lost stream is opened again, and its first list replaces the old one.
    vi.mocked(client.listConversations).mockResolvedValue({ conversations: [summary("d", "Fourth", 4n)] } as never);
    await act(async () => lists()[0].fail(new ConnectError("offline", Code.Unavailable)));
    await until(() => listTitles().join() === "Fourth", "the list from a new stream");
    expect(lists()).toHaveLength(2);
    expect(container.querySelector(".error-toast")).toBeNull();
  } finally {
    vi.mocked(client.listConversations).mockResolvedValue({ conversations: [] } as never);
  }
});

it("closes the list stream when signing out, and signs out when it is no longer authenticated", async () => {
  window.history.replaceState(null, "", "/c/saved");
  vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 204 })));
  localStorage.setItem("bruh-draft-other", "Unsent elsewhere");
  await act(async () => root.render(<App />));
  await settle();
  expect(lists()).toHaveLength(1);
  await act(async () => button("Sign out").click());
  await settle();
  expect(container.querySelector('input[type="password"]')).not.toBeNull();
  expect(localStorage.getItem("bruh-draft-other")).toBeNull();
  expect(lists()[0].signal.aborted).toBe(true);
  await act(async () => root.unmount());
  root = createRoot(container);
  rpc.lists = [];
  localStorage.setItem("bruh-draft-other", "Unsent elsewhere");
  await act(async () => root.render(<App />));
  await settle();
  await act(async () => lists()[0].fail(new ConnectError("expired", Code.Unauthenticated)));
  await settle();
  expect(container.querySelector('input[type="password"]')).not.toBeNull();
  // An expired sign-in is not signing out: the draft waits to be sent.
  expect(localStorage.getItem("bruh-draft-other")).toBe("Unsent elsewhere");
});

it("closes the list stream when unmounting", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await act(async () => root.unmount());
  root = createRoot(container);
  expect(lists()[0].signal.aborted).toBe(true);
});

it("forks while generating with a fresh composer and without sending or stopping", async () => {
  localStorage.setItem("bruh-draft-new-1", "Unsent source thought");
  await renderNew();
  await snapshot([{ status: status("root", { state: AgentState.RUNNING }) }]);
  const fork = container.querySelector<HTMLButtonElement>('[aria-label="Fork conversation"]')!;
  expect(fork.disabled).toBe(false);
  expect(container.querySelector<HTMLTextAreaElement>("textarea")!.value).toBe("Unsent source thought");
  const sends = vi.mocked(client.send).mock.calls.length;
  const stops = vi.mocked(client.stop).mock.calls.length;
  await act(async () => fork.click());
  const dialog = document.querySelector('[role="dialog"]')!;
  expect(dialog.querySelector('[data-slot="dialog-title"]')?.textContent).toBe("Fork conversation");
  expect(dialog.textContent).toContain("Unfinished streamed text and reasoning");
  expect(dialog.textContent).toContain("share working files");
  const confirm = [...dialog.querySelectorAll("button")].find((button) => button.textContent?.includes("Fork and open"))!;
  await act(async () => confirm.click());
  await settle();
  expect(client.forkConversation).toHaveBeenCalledWith({ sourceConversationId: "new-1", idempotencyKey: expect.stringMatching(/^[0-9a-f-]{36}$/) });
  expect(live().map((stream) => stream.id)).toEqual(["fork-1"]);
  await snapshot();
  expect(container.querySelector<HTMLTextAreaElement>("textarea")!.value).toBe("");
  expect(localStorage.getItem("bruh-draft-new-1")).toBe("Unsent source thought");
  expect(vi.mocked(client.send).mock.calls.length).toBe(sends);
  expect(vi.mocked(client.stop).mock.calls.length).toBe(stops);
  expect(container.querySelector(".connection-banner")?.textContent).toContain("committed publication 7 (11 records)");
});

it("uses a new key only after explicitly choosing a separate fork request", async () => {
  const key = "00000000-0000-4000-8000-000000000001";
  sessionStorage.setItem("bruh-fork-new-1", key);
  vi.mocked(client.forkConversation).mockRejectedValueOnce(new ConnectError("Original cutoff cannot be recaptured; use a new key", Code.FailedPrecondition));
  await renderNew();
  await snapshot();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Fork conversation"]')!.click());
  const dialogButton = (text: string) => [...document.querySelectorAll('[role="dialog"] button')].find((button) => button.textContent?.includes(text)) as HTMLButtonElement;
  await act(async () => dialogButton("Fork and open").click());
  expect(sessionStorage.getItem("bruh-fork-new-1")).toBe(key);
  await act(async () => dialogButton("Start a separate fork request").click());
  expect(client.forkConversation).toHaveBeenCalledTimes(1);
  expect(sessionStorage.getItem("bruh-fork-new-1")).toBeNull();
  await act(async () => dialogButton("Fork and open").click());
  const keys = vi.mocked(client.forkConversation).mock.calls.map(([request]) => request.idempotencyKey);
  expect(keys[0]).toBe(key);
  expect(keys[1]).not.toBe(key);
  expect(keys[1]).toMatch(/^[0-9a-f-]{36}$/);
});

it("reuses the persisted fork key after a lost response", async () => {
  const key = "00000000-0000-4000-8000-000000000001";
  sessionStorage.setItem("bruh-fork-new-1", key);
  vi.mocked(client.forkConversation).mockRejectedValueOnce(new ConnectError("connection lost", Code.Unavailable));
  await renderNew();
  await snapshot();
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Fork conversation"]')!.click());
  const confirm = () => [...document.querySelectorAll('[role="dialog"] button')].find((button) => /Fork and open|Retry fork/.test(button.textContent ?? "")) as HTMLButtonElement;
  await act(async () => confirm().click());
  expect(document.querySelector('[role="dialog"]')?.textContent).toContain("Retry uses the same fork request");
  expect(sessionStorage.getItem("bruh-fork-new-1")).toBe(key);
  await act(async () => confirm().click());
  await settle();
  expect(vi.mocked(client.forkConversation).mock.calls.map(([request]) => request.idempotencyKey)).toEqual([key, key]);
  expect(sessionStorage.getItem("bruh-fork-new-1")).toBeNull();
  expect(live().map((stream) => stream.id)).toEqual(["fork-1"]);
});

it("wakes offline backoff immediately on online or composer input and enables sending as soon as snapshot arrives", async () => {
  window.history.replaceState(null, "", "/c/saved");
  localStorage.setItem("bruh-draft-saved", "ready to send");
  await act(async () => root.render(<App />));
  await settle();
  expect(live().map((s) => s.id)).toEqual(["saved"]);
  // Simulate several offline failures so backoff would otherwise be waiting.
  for (let i = 0; i < 4; i++) {
    await act(async () => {
      live()[0].fail(new ConnectError("offline", Code.Unavailable));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(container.querySelector(".connection-status")?.textContent).toBe("Offline");
    await act(async () => {
      window.dispatchEvent(new Event("online"));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(live().map((s) => s.id)).toEqual(["saved"]);
  }
  // Drop again and wake by focusing the composer instead of waiting for the timer.
  await act(async () => {
    live()[0].fail(new ConnectError("offline", Code.Unavailable));
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  expect(container.querySelector(".connection-status")?.textContent).toBe("Offline");
  const textarea = container.querySelector<HTMLTextAreaElement>("textarea")!;
  await act(async () => {
    textarea.dispatchEvent(new FocusEvent("focus", { bubbles: true }));
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  expect(live().map((s) => s.id)).toEqual(["saved"]);
  // Snapshot makes both Connected and the send button ready without waiting for requestAnimationFrame.
  await act(async () => {
    const [stream] = live();
    stream.push({
      case: "snapshot",
      value: { conversationId: stream.id, title: "", titleRevision: 0n, agents: [{ status: status("root") }] } as never,
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
  expect(container.querySelector(".connection-status")?.textContent).toBe("Connected");
  const sendBtn = container.querySelector<HTMLButtonElement>(".send-button")!;
  expect(sendBtn.disabled).toBe(false);
});

it("keeps a slow restore read-only while heartbeats arrive before its first snapshot", async () => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"], shouldAdvanceTime: true });
  try {
    window.history.replaceState(null, "", "/c/large");
    localStorage.setItem("bruh-draft-large", "Continue");
    await act(async () => root.render(<App />));
    await settle();
    const [stream] = live();
    // Setup and journal replay can outlast both the five-second connection
    // timeout and the thirty-second stall limit, without transcript bytes yet.
    for (let beat = 0; beat < 4; beat++) {
      await act(async () => stream.push({ case: "heartbeat", value: {} } as never));
      await act(async () => vi.advanceTimersByTime(20_000));
      expect(live()).toEqual([stream]);
      expect(streams()).toHaveLength(1);
      expect(container.querySelector(".connection-status")?.textContent).toBe("Connecting");
      expect(container.querySelector(".conversation-loading")?.textContent).toBe("Loading messages…");
      expect(container.querySelector<HTMLButtonElement>(".send-button")?.disabled).toBe(true);
    }
    await snapshot();
    expect(container.querySelector(".connection-status")?.textContent).toBe("Connected");
    expect(container.querySelector(".conversation-loading")).toBeNull();
    expect(container.querySelector<HTMLButtonElement>(".send-button")?.disabled).toBe(false);
  } finally {
    vi.useRealTimers();
  }
});

it("keeps waiting for a snapshot while its bytes still arrive, and gives up once they stop", async () => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"], shouldAdvanceTime: true });
  try {
    window.history.replaceState(null, "", "/c/large");
    await act(async () => root.render(<App />));
    await settle();
    expect(live().map((s) => s.id)).toEqual(["large"]);
    // A large conversation over a slow link: far past the connect timeout,
    // chunk after chunk of the one snapshot message.
    for (let second = 0; second < 20; second++) {
      await act(async () => {
        live()[0].progress();
        vi.advanceTimersByTime(1000);
      });
    }
    expect(streams().map((s) => s.id)).toEqual(["large"]);
    expect(container.querySelector(".connection-status")?.textContent).toBe("Connecting");
    expect(container.querySelector(".conversation-loading")?.textContent).toBe("Loading messages…");
    expect(container.querySelector<HTMLButtonElement>(".send-button")?.disabled).toBe(true);
    // Interacting while it loads does not throw away what has arrived.
    await act(async () => {
      live()[0].progress();
      window.dispatchEvent(new Event("focus"));
    });
    expect(streams().map((s) => s.id)).toEqual(["large"]);
    // The link goes quiet: once nothing has come for the stall limit, try again.
    await act(async () => {
      vi.advanceTimersByTime(30_000);
    });
    expect(streams()[0].signal.aborted).toBe(true);
    expect(container.querySelector(".connection-status")?.textContent).toBe("Offline");
    expect(container.querySelector(".conversation-loading")).toBeNull();
    expect(container.querySelector(".send-button .animate-spin")).toBeNull();
  } finally {
    vi.useRealTimers();
  }
});

const cachedMessage = (text: string) => create(EntrySchema, {
  kind: { case: "message", value: { role: Message_Role.ASSISTANT, text } },
});
/**
 * Gives the transcript's scroller the geometry jsdom does not compute: a view
 * `height` tall, scrolled to `view.top`. Returns what puts jsdom's back.
 */
function scrollerGeometry(view: { top: number }, height: number) {
  const scroller = (element: Element) => element.classList.contains("transcript-scroll");
  const saved = (["scrollTop", "clientHeight"] as const).map(name => [name, Object.getOwnPropertyDescriptor(Element.prototype, name)!] as const);
  Object.defineProperty(Element.prototype, "scrollTop", {
    configurable: true,
    get(this: Element) { return scroller(this) ? view.top : 0; },
    set(this: Element, top: number) { if (scroller(this)) view.top = top; },
  });
  Object.defineProperty(Element.prototype, "clientHeight", {
    configurable: true,
    get(this: Element) { return scroller(this) ? height : 0; },
  });
  return () => { for (const [name, descriptor] of saved) Object.defineProperty(Element.prototype, name, descriptor); };
}
const scrollTranscript = () => act(async () => {
  container.querySelector(".transcript-scroll")!.dispatchEvent(new Event("scroll"));
});
function seedTranscript(children: ReturnType<typeof create<typeof AgentSchema>>[] = []) {
  const log = new TranscriptLog("saved", create(SnapshotSchema, {
    conversationId: "saved",
    agents: [create(AgentSchema, {
      status: status("root"), transcriptEpoch: 42n, transcriptRevision: 3n,
      transcript: [cachedMessage("Cached answer")],
    }), ...children],
  }));
  cachedRows.set("saved", log.encode()!);
  window.history.replaceState(null, "", "/c/saved");
  localStorage.setItem("bruh-draft-saved", "Continue");
}

it("shows restore progress through authentication, cache reads and the first live snapshot", async () => {
  window.history.replaceState(null, "", "/c/saved");
  localStorage.setItem("bruh-draft-saved", "Continue");
  let authenticate!: (value: { cwd: string; maxUploadBytes: bigint }) => void;
  let readCache!: (value: undefined) => void;
  vi.mocked(client.getAccount).mockImplementationOnce(() => new Promise(resolve => { authenticate = value => resolve({ ...value, $typeName: "bruh.web.v1.GetAccountResponse" }); }));
  vi.mocked(transcriptStorage.get).mockImplementationOnce(() => new Promise(resolve => { readCache = resolve; }));
  await act(async () => root.render(<App />));
  expect(live()).toEqual([]);
  expect(container.querySelector(".conversation-loading")?.textContent).toBe("Loading messages…");
  expect(container.querySelector(".welcome")).toBeNull();

  await act(async () => authenticate({ cwd: "/fixture", maxUploadBytes: 1024n }));
  await settle();
  expect(live()).toEqual([]);
  expect(container.querySelector('.conversation-loading[role="status"] .animate-spin')).not.toBeNull();
  expect(container.querySelector(".send-button .animate-spin")).not.toBeNull();
  expect(container.querySelector<HTMLTextAreaElement>("textarea")?.value).toBe("Continue");
  expect(container.querySelector<HTMLTextAreaElement>("textarea")?.readOnly).toBe(false);

  await act(async () => readCache(undefined));
  await settle();
  expect(live().map(stream => stream.id)).toEqual(["saved"]);
  await act(async () => live()[0].progress());
  expect(container.querySelector(".conversation-loading")).not.toBeNull();
  expect(container.querySelector<HTMLButtonElement>(".send-button")?.disabled).toBe(true);
  expect(container.querySelector(".welcome")).toBeNull();
  expect(container.textContent).not.toContain("Nothing here yet.");

  await snapshot([{ status: status("root"), transcript: [cachedMessage("Restored answer")] }] as never);
  expect(container.querySelector(".test-transcript")?.textContent).toBe("Restored answer");
  expect(container.querySelector(".conversation-loading")).toBeNull();
  expect(container.querySelector(".send-button .animate-spin")).toBeNull();
  expect(container.querySelector<HTMLButtonElement>(".send-button")?.disabled).toBe(false);
});

it("hydrates authenticated cached messages and resumes with only missing entries", async () => {
  seedTranscript();
  await act(async () => root.render(<App />));
  await settle();
  expect(live()[0].transcriptCache[0]).toMatchObject({ agent: "root", epoch: 42n, revision: 3n, start: 0n, end: 1n });
  expect(container.querySelector(".test-transcript")?.textContent).toBe("Cached answer");
  expect(container.querySelector(".conversation-loading")?.textContent).toBe("Loading messages…");
  expect(container.querySelector('.conversation[aria-busy="true"]')).not.toBeNull();
  expect(container.querySelector<HTMLButtonElement>(".send-button")?.disabled).toBe(true);
  await snapshot([{
    status: status("root"), transcriptEpoch: 42n, transcriptRevision: 3n,
    transcriptResumed: true, transcriptStart: 1n, transcript: [cachedMessage("New answer")],
  }] as never);
  expect([...container.querySelectorAll(".test-transcript")].map(node => node.textContent)).toEqual(["Cached answer", "New answer"]);
  expect(container.querySelector(".conversation-loading")).toBeNull();
  expect(container.querySelector('.conversation[aria-busy="false"]')).not.toBeNull();
  expect(container.querySelector<HTMLButtonElement>(".send-button")?.disabled).toBe(false);
  await act(async () => {
    live()[0].fail(new ConnectError("offline", Code.Unavailable));
    await new Promise(resolve => setTimeout(resolve, 0));
    window.dispatchEvent(new Event("online"));
    await new Promise(resolve => setTimeout(resolve, 0));
  });
  expect(live()[0].transcriptCache[0].end).toBe(2n);
  expect(container.querySelector(".conversation-loading")).not.toBeNull();
  expect(container.querySelector(".send-button .animate-spin")).not.toBeNull();
  await snapshot([{
    status: status("root"), transcriptEpoch: 42n, transcriptRevision: 3n,
    transcriptResumed: true, transcriptStart: 2n, transcript: [],
  }] as never);
  expect([...container.querySelectorAll(".test-transcript")].map(node => node.textContent)).toEqual(["Cached answer", "New answer"]);
});

it("never reads or displays cached transcripts before authentication and clears them on unary expiry", async () => {
  seedTranscript();
  let authenticate!: (value: { cwd: string; maxUploadBytes: bigint }) => void;
  vi.mocked(client.getAccount).mockImplementationOnce(() => new Promise(resolve => { authenticate = value => resolve({ ...value, $typeName: "bruh.web.v1.GetAccountResponse" }); }));
  const gets = vi.mocked(transcriptStorage.get).mock.calls.length;
  await act(async () => root.render(<App />));
  expect(vi.mocked(transcriptStorage.get).mock.calls.length).toBe(gets);
  expect(live()).toEqual([]);
  expect(container.querySelector(".test-transcript")).toBeNull();
  await act(async () => authenticate({ cwd: "/fixture", maxUploadBytes: 1024n }));
  await settle();
  expect(container.querySelector(".test-transcript")?.textContent).toBe("Cached answer");
  const stream = live()[0];
  await act(async () => {
    authenticationExpired.dispatchEvent(new Event("expired"));
    await new Promise(resolve => setTimeout(resolve, 0));
  });
  expect(stream.signal.aborted).toBe(true);
  expect(transcriptStorage.clear).toHaveBeenCalled();
  expect(cachedRows.size).toBe(0);
  expect(container.querySelector(".test-transcript")).toBeNull();
});

it("does not let a late account response reauthenticate after an expiry event", async () => {
  seedTranscript();
  let authenticate!: (value: { cwd: string; maxUploadBytes: bigint }) => void;
  vi.mocked(client.getAccount).mockImplementationOnce(() => new Promise(resolve => { authenticate = value => resolve({ ...value, $typeName: "bruh.web.v1.GetAccountResponse" }); }));
  const reads = vi.mocked(transcriptStorage.get).mock.calls.length;
  await act(async () => root.render(<App />));
  const [, options] = vi.mocked(client.getAccount).mock.calls.at(-1)!;
  await act(async () => authenticationExpired.dispatchEvent(new Event("expired")));
  expect(options?.signal?.aborted).toBe(true);
  await act(async () => authenticate({ cwd: "/fixture", maxUploadBytes: 1024n }));
  await settle();
  expect(live()).toEqual([]);
  expect(vi.mocked(transcriptStorage.get).mock.calls.length).toBe(reads);
  expect(cachedRows.size).toBe(0);
  expect(container.querySelector('input[type="password"]')).not.toBeNull();
});

it("keeps cached agents read-only until a fresh snapshot arrives", async () => {
  seedTranscript([create(AgentSchema, {
    status: status("child", { parent: "root", depth: 1 }), transcriptEpoch: 8n,
    transcript: [cachedMessage("Child answer")],
  })]);
  await act(async () => root.render(<App />));
  await settle();
  expect(container.querySelector<HTMLButtonElement>('[aria-label="Delete child"]')?.disabled).toBe(true);
  await snapshot([
    { status: status("root") },
    { status: status("child", { parent: "root", depth: 1 }) },
  ]);
  expect(container.querySelector<HTMLButtonElement>('[aria-label="Delete child"]')?.disabled).toBe(false);
});

it("retries without cursors when a resumed snapshot does not match its cache", async () => {
  seedTranscript();
  await act(async () => root.render(<App />));
  await settle();
  const first = live()[0];
  await snapshot([{
    status: status("root"), transcriptEpoch: 999n, transcriptRevision: 3n,
    transcriptResumed: true, transcriptStart: 1n, transcript: [],
  }] as never);
  await settle();
  expect(first.signal.aborted).toBe(true);
  expect(live()[0].transcriptCache).toEqual([]);
  expect(container.querySelector<HTMLButtonElement>(".send-button")?.disabled).toBe(true);
  await snapshot([{
    status: status("root"), transcriptEpoch: 999n, transcript: [cachedMessage("Authoritative replacement")],
  }] as never);
  expect([...container.querySelectorAll(".test-transcript")].map(node => node.textContent)).toEqual(["Authoritative replacement"]);
});

it("does not let a delayed cache read from a previous conversation replace the active cache log", async () => {
  const bytes = (id: string, epoch: bigint, start = 0n) => new TranscriptLog(id, create(SnapshotSchema, {
    conversationId: id, agents: [create(AgentSchema, {
      status: status("root"), transcriptEpoch: epoch, transcriptStart: start,
      transcript: [cachedMessage(`${id} answer`)],
    })],
  })).encode()!;
  const a = bytes("chat-a", 10n);
  cachedRows.set("chat-b", bytes("chat-b", 20n, 1n));
  window.history.replaceState(null, "", "/c/chat-a");
  let resolveA!: (bytes: Uint8Array) => void;
  vi.mocked(transcriptStorage.get).mockImplementationOnce(() => new Promise(done => { resolveA = done; }));
  vi.mocked(client.listConversations).mockResolvedValue({ conversations: [
    { id: "chat-a", title: "Conversation A", model: "mock-1", activity: 2n, revision: 0n, cwd: "/fixture" },
    { id: "chat-b", title: "Conversation B", model: "mock-1", activity: 1n, revision: 0n, cwd: "/fixture" },
  ] } as never);
  try {
    await act(async () => root.render(<App />));
    await settle();
    expect(live()).toEqual([]);
    await act(async () => button("Conversation B").click());
    await settle();
    expect(live().map(stream => stream.id)).toEqual(["chat-b"]);
    await snapshot([{
      status: status("root"), transcriptEpoch: 20n, transcriptStart: 1n,
      transcript: [cachedMessage("chat-b answer")],
    }] as never);
    await act(async () => resolveA(a));
    await settle();
    expect(container.querySelector(".test-transcript")?.textContent).toBe("chat-b answer");
    vi.mocked(client.getTranscript).mockResolvedValueOnce({ start: 0n, entries: [cachedMessage("Earlier B")] } as never);
    const restore = scrollerGeometry({ top: 0 }, 600);
    try {
      await scrollTranscript();
      await settle();
    } finally { restore(); }
    expect(client.getTranscript).toHaveBeenCalledTimes(1);
    await act(async () => root.unmount());
    root = createRoot(container);
    const b = decodeTranscriptCache("chat-b", cachedRows.get("chat-b"))!.agents[0];
    expect(b.transcriptStart).toBe(0n);
    expect(b.transcript).toHaveLength(2);
    expect(live()).toEqual([]);
  } finally { vi.mocked(client.listConversations).mockResolvedValue({ conversations: [] } as never); }
});

it("discards a delayed history page if Watch enriches an older result in the meantime", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot([{ status: status("root"), transcriptEpoch: 42n, transcriptStart: 2n, transcript: [cachedMessage("Latest answer")] }] as never);
  let resolve!: (page: never) => void;
  vi.mocked(client.getTranscript).mockImplementationOnce(() => new Promise(done => { resolve = done; }));
  const restore = scrollerGeometry({ top: 0 }, 600);
  onTestFinished(restore);
  await scrollTranscript();
  expect(client.getTranscript).toHaveBeenCalledWith({ conversationId: "saved", agent: "root", before: 2n, epoch: 42n });
  await act(async () => {
    live()[0].push({ case: "agent", value: {
      agent: "root", transcriptRevision: 1n,
      change: { case: "entry", value: create(EntrySchema, { kind: { case: "toolResult", value: { id: "old", output: "Enriched output" } } }) },
    } as never });
    await new Promise(done => setTimeout(done, 0));
    const callbacks = [...frames.values()]; frames.clear(); for (const callback of callbacks) callback(0);
  });
  await act(async () => resolve({ start: 0n, entries: [
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "old", name: "bash", args: "{}" } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "old", output: "Stale output" } } }),
  ] } as never));
  expect(container.textContent).not.toContain("Stale output");
  await act(async () => root.unmount());
  root = createRoot(container);
  const persisted = decodeTranscriptCache("saved", cachedRows.get("saved"))!.agents[0];
  expect(persisted.transcriptRevision).toBe(1n);
  expect(persisted.transcriptStart).toBe(2n);
  expect(persisted.transcript).toHaveLength(1);
});

it("loads earlier pages by itself, one at a time, while fewer than three screens lie above the view", async () => {
  const view = { top: 5000 };
  onTestFinished(scrollerGeometry(view, 600));
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  let resolve!: (page: never) => void;
  vi.mocked(client.getTranscript).mockImplementationOnce(() => new Promise(done => { resolve = done; }));
  await snapshot([{ status: status("root"), transcriptEpoch: 42n, transcriptStart: 4n, transcript: [cachedMessage("Latest answer")] }] as never);
  // Far from the top: nothing to load yet, and no button to press.
  expect(client.getTranscript).not.toHaveBeenCalled();
  expect(button("Show earlier messages")).toBeUndefined();
  view.top = 1700;
  await scrollTranscript();
  await scrollTranscript();
  expect(client.getTranscript).toHaveBeenCalledTimes(1);
  expect(client.getTranscript).toHaveBeenLastCalledWith({ conversationId: "saved", agent: "root", before: 4n, epoch: 42n });
  expect(container.textContent).toContain("Loading earlier messages…");
  // Still within three screens of the top once it is in: the next page.
  vi.mocked(client.getTranscript).mockResolvedValueOnce({ start: 0n, entries: [cachedMessage("First answer")] } as never);
  await act(async () => resolve({ start: 2n, entries: [cachedMessage("Second answer")] } as never));
  await until(() => !container.textContent!.includes("Loading earlier messages…"), "the start of the transcript");
  expect(vi.mocked(client.getTranscript).mock.calls.map(([request]) => request.before)).toEqual([4n, 2n]);
  expect([...container.querySelectorAll(".test-transcript")].map(node => node.textContent)).toEqual(["First answer", "Second answer", "Latest answer"]);
});

it("does not load earlier pages for a transcript that is not on screen", async () => {
  onTestFinished(scrollerGeometry({ top: 0 }, 0));
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot([{ status: status("root"), transcriptEpoch: 42n, transcriptStart: 4n, transcript: [cachedMessage("Latest answer")] }] as never);
  await scrollTranscript();
  expect(client.getTranscript).not.toHaveBeenCalled();
});

it("shows a page that failed in place of the loading row, and loads it again on Try again", async () => {
  onTestFinished(scrollerGeometry({ top: 0 }, 600));
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  vi.mocked(client.getTranscript).mockRejectedValueOnce(new ConnectError("history unavailable", Code.Unavailable));
  await snapshot([{ status: status("root"), transcriptEpoch: 42n, transcriptStart: 2n, transcript: [cachedMessage("Latest answer")] }] as never);
  await until(() => container.textContent!.includes("Could not load earlier messages"), "the failure");
  await scrollTranscript();
  expect(client.getTranscript).toHaveBeenCalledTimes(1);
  vi.mocked(client.getTranscript).mockResolvedValueOnce({ start: 0n, entries: [cachedMessage("Earlier answer")] } as never);
  await act(async () => button("Try again").click());
  await until(() => container.textContent!.includes("Earlier answer"), "the earlier page");
  expect(container.textContent).not.toContain("Could not load earlier messages");
});

it("lays out transcript rows near the view, including rows that go in later", async () => {
  const observers: { callback: IntersectionObserverCallback; targets: Set<Element>; margin?: string }[] = [];
  vi.stubGlobal("IntersectionObserver", class {
    entry: (typeof observers)[number];
    constructor(callback: IntersectionObserverCallback, options?: IntersectionObserverInit) {
      this.entry = { callback, targets: new Set(), margin: options?.rootMargin };
      observers.push(this.entry);
    }
    observe(target: Element) { this.entry.targets.add(target); }
    unobserve(target: Element) { this.entry.targets.delete(target); }
    disconnect() { this.entry.targets.clear(); }
  });
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot([{ status: status("root"), transcriptEpoch: 42n, transcript: [cachedMessage("First"), cachedMessage("Second")] }] as never);
  await settle();
  const near = observers.find(o => [...o.targets].some(t => t.parentElement?.classList.contains("transcript")))!;
  expect(near.margin).toBe(`${2 * window.innerHeight}px 0px`);
  const row = (text: string) => [...container.querySelectorAll(".transcript > *")].find(node => node.textContent === text)!;
  expect(near.targets.has(row("First"))).toBe(true);
  await act(async () => near.callback([{ target: row("First"), isIntersecting: true } as unknown as IntersectionObserverEntry], {} as IntersectionObserver));
  expect(row("First").hasAttribute("data-near")).toBe(true);
  await act(async () => near.callback([{ target: row("First"), isIntersecting: false } as unknown as IntersectionObserverEntry], {} as IntersectionObserver));
  expect(row("First").hasAttribute("data-near")).toBe(false);
  await act(async () => {
    live()[0].push({ case: "agent", value: { agent: "root", transcriptRevision: 0n, change: { case: "entry", value: cachedMessage("Third") } } as never });
    await new Promise(done => setTimeout(done, 0));
    const callbacks = [...frames.values()]; frames.clear(); for (const callback of callbacks) callback(0);
  });
  await until(() => row("Third") !== undefined, "the new row");
  await settle();
  expect(near.targets.has(row("Third"))).toBe(true);
});

it("keeps what is on screen in place when a page goes in above it", async () => {
  const view = { top: 250 };
  onTestFinished(scrollerGeometry(view, 100));
  // A column of rows: the loading row and the date 20 px, every block 300.
  const height = (row: Element) => row.hasAttribute("data-transcript-head") ? 20 : 300;
  const rect = vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
    const rows = this.parentElement?.classList.contains("transcript") ? [...this.parentElement.children] : null;
    let top = 0;
    if (rows) {
      top = -view.top;
      for (const row of rows.slice(0, rows.indexOf(this))) top += height(row);
    }
    const h = rows ? height(this) : 0;
    return { top, bottom: top + h, y: top, left: 0, right: 0, x: 0, width: 0, height: h, toJSON() {} } as DOMRect;
  });
  onTestFinished(() => rect.mockRestore());
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  let resolve!: (page: never) => void;
  vi.mocked(client.getTranscript).mockImplementationOnce(() => new Promise(done => { resolve = done; }));
  await snapshot([{ status: status("root"), transcriptEpoch: 42n, transcriptStart: 3n, transcript: [cachedMessage("Shown first"), cachedMessage("Shown second")] }] as never);
  const shown = () => [...container.querySelectorAll(".test-transcript")].find(node => node.textContent === "Shown first")!;
  await until(() => shown() !== undefined, "the window");
  const before = shown().getBoundingClientRect().top;
  expect(before).toBe(-210);
  await act(async () => resolve({ start: 0n, entries: ["One", "Two", "Three"].map(cachedMessage) } as never));
  await settle();
  // Three blocks went in above, and the loading row went: 900 - 20 further down.
  expect(view.top).toBe(250 + 880);
  expect(shown().getBoundingClientRect().top).toBe(before);
});

it("coalesces settled-entry writes and resumes persisted entries after remount", async () => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"], shouldAdvanceTime: true });
  try {
    window.history.replaceState(null, "", "/c/saved");
    const writes = vi.mocked(transcriptStorage.put).mock.calls.length;
    await act(async () => root.render(<App />));
    await settle();
    await snapshot([{ status: status("root"), transcriptEpoch: 42n, transcript: [cachedMessage("First")] }] as never);
    await act(async () => {
      live()[0].push({ case: "agent", value: { agent: "root", transcriptRevision: 0n, change: { case: "entry", value: cachedMessage("Second") } } as never });
      live()[0].push({ case: "agent", value: { agent: "root", change: { case: "delta", value: { text: "Unfinished" } } } as never });
      await new Promise(resolve => setTimeout(resolve, 0));
    });
    expect(vi.mocked(transcriptStorage.put).mock.calls.length).toBe(writes);
    await act(async () => { await vi.advanceTimersByTimeAsync(500); });
    expect(vi.mocked(transcriptStorage.put).mock.calls.length).toBe(writes + 1);
    expect(decodeTranscriptCache("saved", cachedRows.get("saved"))?.agents[0].transcript).toHaveLength(2);
    await act(async () => root.unmount());
    root = createRoot(container);
    await act(async () => root.render(<App />));
    await settle();
    expect(live()[0].transcriptCache[0]).toMatchObject({ epoch: 42n, end: 2n });
    expect([...container.querySelectorAll(".test-transcript")].map(node => node.textContent)).toEqual(["First", "Second"]);
  } finally { vi.useRealTimers(); }
});

it("shows the session title in the topbar, omits input delivery, and offers Try again only when a turn failed", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  const userMessage = create(EntrySchema, {
    kind: { case: "message", value: { role: Message_Role.USER, text: "Very cool" } },
  });
  await snapshot([{
    status: status("root"),
    transcript: [userMessage, cachedMessage("Glad it's working smoothly!")],
    delivery: { owner: "inbox", generation: 1n, revision: 1n, inputs: [{ id: 1n, status: "submitted" }], waits: [] },
  }] as never, "Node compatibility run", 1n);
  const topbarTitle = container.querySelector(".topbar-title")!;
  expect(topbarTitle.textContent).toBe("Node compatibility run");
  expect(topbarTitle.classList.contains("is-empty")).toBe(false);
  // The page's one level-one heading, whatever the header's width does to it.
  expect(topbarTitle.tagName).toBe("H1");
  expect(topbarTitle.getAttribute("title")).toBe("Node compatibility run");
  expect(container.querySelectorAll("h1")).toHaveLength(1);
  expect(container.querySelector(".input-delivery")).toBeNull();
  expect(button("Try again")).toBeUndefined();

  await snapshot([{
    status: status("root", { lastError: "503 upstream unavailable" }),
    transcript: [userMessage],
  }] as never, "Node compatibility run", 1n);
  expect(button("Try again")).not.toBeUndefined();
});

it("leaves the level-one heading to a new conversation's start page, and names it plainly in the header", async () => {
  await renderNew();
  await snapshot([{ status: status("root") }]);
  const title = container.querySelector(".topbar-title")!;
  expect(title.tagName).toBe("SPAN");
  expect(title.textContent).toBe("New conversation");
  expect(title.classList.contains("is-empty")).toBe(true);
  expect(container.querySelectorAll("h1")).toHaveLength(1);
  expect(container.querySelector("h1")?.closest(".project-hero")).not.toBeNull();
});

it("offers fork as one header button, no download, and the theme in the workspace menu", async () => {
  localStorage.setItem("bruh-theme", "light");
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never, "Saved", 1n);
  const menu = container.querySelector(".topbar-actions")!;
  expect(menu.querySelector('[aria-label="More actions"]')).toBeNull();
  expect(menu.querySelector('[aria-label="Download conversation"]')).toBeNull();
  const fork = menu.querySelector<HTMLButtonElement>('[aria-label="Fork conversation"]')!;
  expect(fork.textContent).toBe("");
  expect(menu.querySelector('[aria-label*="theme"]')).toBeNull();
  const toggle = button("Switch to dark theme");
  expect(toggle.closest(".workspace-row")).not.toBeNull();
  await act(async () => toggle.click());
  expect(document.documentElement.classList.contains("dark")).toBe(true);
  expect(localStorage.getItem("bruh-theme")).toBe("dark");
  await act(async () => fork.click());
  expect(document.querySelector('[role="dialog"]')?.textContent).toContain("Fork and open");
});

it("asks before resending the last message, naming the risk, and sends it again once confirmed", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  const userMessage = create(EntrySchema, {
    kind: { case: "message", value: { role: Message_Role.USER, text: "Very cool" } },
  });
  await snapshot([{
    status: status("root", { lastError: "503 upstream unavailable" }),
    transcript: [userMessage],
  }] as never, "Node compatibility run", 1n);
  vi.mocked(client.send).mockClear();
  await act(async () => button("Try again").click());
  const dialog = document.querySelector('[role="dialog"]')!;
  expect(dialog.querySelector('[data-slot="dialog-title"]')?.textContent).toBe("Resend the last message?");
  expect(dialog.textContent).toContain("Tools can run again and repeat their changes on this host.");
  // Asking sends nothing.
  expect(client.send).not.toHaveBeenCalled();
  const confirm = [...dialog.querySelectorAll("button")].find((b) => b.textContent?.includes("Try again"))!;
  await act(async () => confirm.click());
  await settle();
  expect(client.send).toHaveBeenCalledOnce();
  expect(client.send).toHaveBeenCalledWith(expect.objectContaining({ text: "Very cool" }));
  expect(document.querySelector('[role="dialog"]')).toBeNull();
});

it("attaches <user-geoloc> on the first send and dedupes until location changes", async () => {
  let onPos: ((pos: GeolocationPosition) => void) | undefined;
  const clearWatch = vi.fn();
  const originalGeo = navigator.geolocation;
  Object.defineProperty(navigator, "geolocation", {
    configurable: true,
    value: {
      watchPosition: vi.fn((cb: (pos: GeolocationPosition) => void) => {
        onPos = cb;
        cb({ coords: { latitude: 51.4779, longitude: -0.0015 } } as GeolocationPosition);
        return 7;
      }),
      clearWatch,
    },
  });
  try {
    window.history.replaceState(null, "", "/c/saved");
    vi.mocked(client.send).mockClear();
    await act(async () => root.render(<App />));
    await settle();
    await snapshot([{ status: status("root") }]);

    const sendMsg = async (value: string) => {
      const textarea = container.querySelector<HTMLTextAreaElement>("textarea")!;
      await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!.call(textarea, value);
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });
      await act(async () => {
        textarea.form!.requestSubmit();
        await new Promise((resolve) => setTimeout(resolve, 0));
      });
    };

    await sendMsg("first message");
    const firstSent = vi.mocked(client.send).mock.calls[0][0].text;
    expect(firstSent).toMatch(/^first message\n\n<user-geoloc>\{"lat":51\.478,"lon":-0\.001(?:,"tz":"[^"]+")?\}<\/user-geoloc>$/);

    // Second send with same location omits <user-geoloc>.
    await sendMsg("second message");
    expect(vi.mocked(client.send).mock.calls[1][0].text).toBe("second message");

    // Moving to a new location attaches the updated <user-geoloc>.
    onPos?.({ coords: { latitude: 37.7749, longitude: -122.4194 } } as GeolocationPosition);
    await sendMsg("third message");
    expect(vi.mocked(client.send).mock.calls[2][0].text).toMatch(
      /^third message\n\n<user-geoloc>\{"lat":37\.775,"lon":-122\.419(?:,"tz":"[^"]+")?\}<\/user-geoloc>$/,
    );
  } finally {
    Object.defineProperty(navigator, "geolocation", {
      configurable: true,
      value: originalGeo,
    });
  }
});



/** The live stream sends an update, and the next animation frame shows it. */
async function pushUpdate(update: WatchResponse["update"]) {
  await act(async () => {
    live()[0].push(update);
    await new Promise((resolve) => setTimeout(resolve, 0));
    const callbacks = [...frames.values()];
    frames.clear();
    for (const callback of callbacks) callback(0);
  });
}
/** Whose browser the open pane shows. */
const shownAgent = () => container.querySelector(".browser-pane .browser-view")?.getAttribute("data-agent");
const browserStatus = (agent: string, extra: object = {}) => ({
  agent, running: true, control: BrowserControl.AGENT, viewportWidth: 1280, viewportHeight: 800,
  tabs: [{ id: `${agent}-tab`, url: "https://example.com/", title: "Example" }], activeTab: `${agent}-tab`, ...extra,
});

it("opens the conversation's browsers beside it, flags who drives, and offers recorded steps to the composer", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 204 })));
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
  expect(container.querySelector(".browser-toggle-button")).toBeNull();

  await pushUpdate({ case: "browsers", value: { browsers: [{ agent: "root", running: false }] } as never });
  const toggle = container.querySelector<HTMLButtonElement>(".browser-toggle-button")!;
  expect(toggle.getAttribute("aria-label")).toBe("Show browser");
  expect(toggle.title).toBe("Browser: not running");
  expect(toggle.querySelector(".browser-dot")).toBeNull();
  // Running while the agent drives: the plain live dot.
  await pushUpdate({ case: "browsers", value: { browsers: [browserStatus("root")] } as never });
  expect(toggle.getAttribute("aria-label")).toBe("Show browser (running)");
  expect(toggle.title).toBe("Browser: live");
  expect([...toggle.querySelector(".browser-dot")!.classList]).toEqual(["browser-dot"]);
  await pushUpdate({ case: "browsers", value: { browsers: [{ agent: "root", running: false }] } as never });
  expect(toggle.querySelector(".browser-dot")).toBeNull();
  // The pane is a lazy chunk.
  await import("./components/browser-pane");
  await act(async () => toggle.click());
  await settle();
  await settle();
  expect(container.querySelector(".app-layout")!.classList.contains("with-browser")).toBe(true);
  expect(container.querySelector(".browser-pane")?.textContent).toContain("The browser isn't running");
  expect(sessionStorage.getItem("bruh-browser-open")).toBe("1");

  await pushUpdate({
    case: "browsers",
    value: {
      browsers: [{
        agent: "root", running: true, control: BrowserControl.HUMAN, recordedSteps: 2,
        viewportWidth: 1280, viewportHeight: 800, tabs: [{ id: "t1", url: "https://example.com/", title: "Example" }], activeTab: "t1",
      }],
    } as never,
  });
  expect(toggle.querySelector(".browser-dot")?.classList.contains("human")).toBe(true);
  expect(container.querySelector(".browser-pane")?.textContent).toContain("You're in control");
  const chip = container.querySelector(".browser-steps-chip")!;
  expect(chip.textContent).toContain("2 steps will be sent with your message");
  await act(async () => chip.querySelector<HTMLButtonElement>("[aria-label='Discard recorded browser steps']")!.click());
  expect(client.controlBrowser).toHaveBeenCalledWith({ conversationId: "saved", agent: "root", action: BrowserControlAction.DISCARD });

  await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='Close browser']")!.click());
  expect(container.querySelector(".browser-pane")).toBeNull();
  expect(container.querySelector(".app-layout")!.classList.contains("with-browser")).toBe(false);
  expect(sessionStorage.getItem("bruh-browser-open")).toBeNull();
});

it("offers only the messaged agent's steps, and hands its browser back through the pane", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 204 })));
  vi.mocked(client.controlBrowser).mockClear();
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot([{ status: status("root") }, { status: status("lead", { parent: "root", depth: 1 }) }] as never);
  await pushUpdate({
    case: "browsers",
    value: { browsers: [browserStatus("root"), browserStatus("lead", { control: BrowserControl.HUMAN, recordedSteps: 3 })] } as never,
  });
  // Root is messaged: lead's steps go with a message to lead, not this one.
  expect(container.querySelector(".browser-steps-chip")).toBeNull();
  await import("./components/browser-pane");
  await act(async () => container.querySelector<HTMLButtonElement>(".browser-toggle-button")!.click());
  await settle();
  expect(shownAgent()).toBe("root");

  await act(async () => button("lead").click());
  await settle();
  expect(container.querySelector(".sp-agent-main[aria-current='true']")?.textContent).toContain("lead");
  expect(container.querySelector(".browser-steps-chip")?.textContent).toContain("3 steps will be sent with your message");
  // Viewing lead shows lead's browser.
  expect(shownAgent()).toBe("lead");
  expect(container.querySelector(".browser-pane")?.textContent).toContain("You're in control");

  await act(async () => button("Return browser").click());
  await settle();
  // The pane's handback, keys up first, for lead's shown tab.
  expect(client.controlBrowser).toHaveBeenCalledOnce();
  expect(client.controlBrowser).toHaveBeenCalledWith({ conversationId: "saved", agent: "lead", action: BrowserControlAction.RELEASE, note: "", tab: "lead-tab" });

  // With no pane there is no held input to let go of: straight to the server.
  await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='Close browser']")!.click());
  await act(async () => button("Return browser").click());
  expect(client.controlBrowser).toHaveBeenLastCalledWith({ conversationId: "saved", agent: "lead", action: BrowserControlAction.RELEASE });
});

it("opens the browser as a sheet on a phone, closing the sidebar, and never by itself on load", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 204 })));
  const width = window.innerWidth;
  Object.defineProperty(window, "innerWidth", { configurable: true, value: 600 });
  try {
    window.history.replaceState(null, "", "/c/saved");
    sessionStorage.setItem("bruh-browser-open", "1");
    await act(async () => root.render(<App />));
    await settle();
    await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
    await pushUpdate({ case: "browsers", value: { browsers: [browserStatus("root", { running: false })] } as never });
    await import("./components/browser-pane");
    await settle();
    expect(container.querySelector(".browser-pane")).toBeNull();
    const layout = container.querySelector(".app-layout")!;
    expect(layout.classList.contains("sidebar-hidden")).toBe(true);
    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='Open sidebar']")!.click());
    expect(layout.classList.contains("sidebar-hidden")).toBe(false);

    await act(async () => container.querySelector<HTMLButtonElement>(".browser-toggle-button")!.click());
    await settle();
    const pane = container.querySelector(".browser-pane")!;
    expect(pane.classList.contains("is-sheet")).toBe(true);
    expect(layout.classList.contains("with-browser")).toBe(false);
    expect(layout.classList.contains("sidebar-hidden")).toBe(true);
  } finally {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
  }
});

it("switches between browser and phone, keeping the chat inert under the phone sheet", async () => {
  vi.stubGlobal("fetch", vi.fn(async (url: string) => url === "/api/phone/devices"
    ? Response.json({ available: true, devices: [{ serial: "demo", name: "Demo", state: "unauthorized" }] })
    : new Response(null, { status: 204 })));
  const width = window.innerWidth;
  const resize = async (value: number) => {
    Object.defineProperty(window, "innerWidth", { configurable: true, value });
    await act(async () => window.dispatchEvent(new Event("resize")));
  };
  try {
    await resize(1366);
    window.history.replaceState(null, "", "/c/saved");
    await act(async () => root.render(<App />));
    await settle();
    await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
    await pushUpdate({ case: "browsers", value: { browsers: [browserStatus("root", { running: false })] } as never });
    const click = (label: string) => act(async () => container.querySelector<HTMLButtonElement>(
      `[aria-label^="${label}"]`,
    )!.click());
    await click("Show browser");
    await until(() => !!container.querySelector('[aria-label="Close browser"]'), "browser pane");
    await click("Show phone");
    await until(() => !!container.querySelector('[aria-label="Close phone"]'), "phone pane");
    expect(container.querySelectorAll(".browser-pane")).toHaveLength(1);
    expect(container.querySelector('[aria-label="Close browser"]')).toBeNull();
    expect(pageEl().hasAttribute("inert")).toBe(false);
    await resize(390);
    expect(container.querySelector('.browser-pane.is-sheet[aria-label="Phone"]')).not.toBeNull();
    expect(pageEl().hasAttribute("inert")).toBe(true);
    expect(sidebarEl().hasAttribute("inert")).toBe(true);
    // The app bar too: its heading is the chat's.
    expect(container.querySelector(".app-bar")!.hasAttribute("inert")).toBe(true);
    expect(pressKey({ key: "k", ctrlKey: true }).defaultPrevented).toBe(false);
    await click("Close phone");
    expect(pageEl().hasAttribute("inert")).toBe(false);
    expect(container.querySelector(".browser-pane")).toBeNull();
  } finally {
    await resize(width);
  }
});

it("opens the sidebar on a phone with a swipe to the right, and closes it with one to the left", async () => {
  const width = window.innerWidth;
  Object.defineProperty(window, "innerWidth", { configurable: true, value: 600 });
  const swipe = (target: Element, points: [number, number][]) =>
    points.forEach(([x, t], i) => {
      const type = i === 0 ? "touchstart" : i === points.length - 1 ? "touchend" : "touchmove";
      const event = new Event(type, { bubbles: true, cancelable: true });
      const point = { identifier: 0, clientX: x, clientY: 300 };
      Object.defineProperties(event, {
        touches: { value: type === "touchend" ? [] : [point] },
        changedTouches: { value: [point] },
        timeStamp: { value: t },
      });
      act(() => {
        target.dispatchEvent(event);
      });
    });
  try {
    window.history.replaceState(null, "", "/c/saved");
    await act(async () => root.render(<App />));
    await settle();
    await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
    const layout = container.querySelector(".app-layout")!;
    expect(layout.classList.contains("sidebar-hidden")).toBe(true);
    // Hidden, its scrim takes no focus or taps.
    expect(container.querySelector(".sidebar-scrim")!.hasAttribute("inert")).toBe(true);

    swipe(container.querySelector(".main-panel")!, [[60, 0], [100, 20], [250, 40], [250, 200]]);
    expect(layout.classList.contains("sidebar-hidden")).toBe(false);
    expect(container.querySelector(".sidebar-scrim")!.hasAttribute("inert")).toBe(false);

    swipe(container.querySelector(".sidebar")!, [[250, 1000], [220, 1010], [120, 1040], [120, 1050]]);
    expect(layout.classList.contains("sidebar-hidden")).toBe(true);
  } finally {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
  }
});

it("keeps the pane's width once a resize is done, within the room the window leaves", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 204 })));
  window.history.replaceState(null, "", "/c/saved");
  sessionStorage.setItem("bruh-browser-open", "1");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
  await import("./components/browser-pane");
  await pushUpdate({ case: "browsers", value: { browsers: [browserStatus("root", { running: false })] } as never });
  await settle();
  // 1024 wide with the sidebar: 380 is all the conversation can spare.
  const pane = container.querySelector<HTMLElement>(".browser-pane")!;
  expect(pane.style.width).toBe("380px");
  const handle = container.querySelector("[role=separator]")!;
  const drag = (type: string, x: number) =>
    act(async () => {
      const event = new MouseEvent(type, { bubbles: true, cancelable: true, clientX: x });
      Object.assign(event, { pointerId: 1, pointerType: "mouse" });
      handle.dispatchEvent(event);
    });
  await drag("pointerdown", 600);
  await drag("pointermove", 640);
  expect(pane.style.width).toBe("340px");
  expect(localStorage.getItem("bruh-browser-width")).toBeNull();
  await drag("pointerup", 650);
  expect(pane.style.width).toBe("330px");
  expect(localStorage.getItem("bruh-browser-width")).toBe("330");
});

it("keeps the conversation when the browser pane's chunk fails to load, and loads it on retry", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 204 })));
  const logged = vi.spyOn(console, "error").mockImplementation(() => {});
  vi.resetModules();
  // The preload when browsers first appear, then the pane's own import.
  let failures = 2;
  vi.doMock("./components/browser-pane", async () => {
    if (failures-- > 0) throw new TypeError("Failed to fetch dynamically imported module");
    return { default: () => <aside className="browser-pane">loaded pane</aside> };
  });
  try {
    const { default: FreshApp } = await import("./App");
    window.history.replaceState(null, "", "/c/saved");
    await act(async () => root.render(<FreshApp />));
    await settle();
    await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
    await pushUpdate({ case: "browsers", value: { browsers: [browserStatus("root")] } as never });
    await act(async () => container.querySelector<HTMLButtonElement>(".browser-toggle-button")!.click());
    await until(() => !!container.querySelector(".browser-pane [role=alert]"), "the failure");
    expect(container.querySelector(".browser-pane [role=alert]")?.textContent).toContain("The browser could not load");
    // The rest of the page is still there.
    expect(container.querySelector(".test-transcript")?.textContent).toBe("Earlier reply");
    expect(container.querySelector("textarea")).not.toBeNull();
    await act(async () => button("Try again").click());
    await until(() => !!container.textContent?.includes("loaded pane"), "the loaded pane");
    expect(container.querySelector(".browser-pane")?.textContent).toBe("loaded pane");
  } finally {
    vi.doUnmock("./components/browser-pane");
    vi.resetModules();
    logged.mockRestore();
  }
});

it("lets the user close a failed phone sheet and return to the conversation", async () => {
  vi.stubGlobal("innerWidth", 390);
  vi.stubGlobal("fetch", vi.fn(async () => Response.json({
    available: true, devices: [{ serial: "demo", name: "Demo", state: "unauthorized" }],
  })));
  const logged = vi.spyOn(console, "error").mockImplementation(() => {});
  vi.resetModules();
  vi.doMock("./components/phone-pane", () => { throw new TypeError("Failed to fetch dynamically imported module"); });
  try {
    const { default: FreshApp } = await import("./App");
    window.history.replaceState(null, "", "/c/saved");
    await act(async () => root.render(<FreshApp />));
    await settle();
    await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
    await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Show phone"]')!.click());
    const alert = () => container.querySelector('.is-sheet[aria-label="Phone"] [role="alert"]');
    await until(() => !!alert(), "the failed phone sheet");
    expect(alert()?.textContent).toContain("The phone could not load");
    expect(pageEl().hasAttribute("inert")).toBe(true);
    const close = [...alert()!.querySelectorAll("button")].find(b => b.textContent === "Close")!;
    await act(async () => close.click());
    expect(container.querySelector(".browser-pane")).toBeNull();
    expect(pageEl().hasAttribute("inert")).toBe(false);
    expect(container.querySelector(".test-transcript")?.textContent).toBe("Earlier reply");
  } finally {
    vi.doUnmock("./components/phone-pane");
    vi.resetModules();
    logged.mockRestore();
  }
});

it("shows the viewed agent's browser, says when it has none, and stops the last one's media", async () => {
  const fetch = vi.fn(async (_url: unknown) => new Response(null, { status: 204 }));
  vi.stubGlobal("fetch", fetch);
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot([
    { status: status("root") },
    { status: status("lead", { parent: "root", depth: 1 }) },
    { status: status("scout", { parent: "root", depth: 1 }) },
  ] as never);
  await pushUpdate({
    case: "browsers",
    value: { browsers: [browserStatus("root"), browserStatus("lead", { running: false, tabs: [], activeTab: "" })] } as never,
  });
  await import("./components/browser-pane");
  const toggle = container.querySelector<HTMLButtonElement>(".browser-toggle-button")!;
  await act(async () => toggle.click());
  await until(() => !!shownAgent(), "the viewed agent's browser");
  // No agent picker: the pane is the viewed agent's.
  expect(container.querySelector(".browser-pane select")).toBeNull();
  expect(shownAgent()).toBe("root");
  // Frames only: the page also polls for phones, which is not this pane's.
  const frames = () => fetch.mock.calls.filter(([url]) => String(url).startsWith("/api/browser/frame"));
  const agentOf = (i: number) => new URL(String(frames()[i][0]), "http://host").searchParams.get("agent");
  await until(() => frames().length > 0, "root's frames");
  expect(agentOf(0)).toBe("root");

  // Lead's browser is not running: it can be opened.
  await act(async () => button("lead").click());
  await settle();
  expect(shownAgent()).toBe("lead");
  expect(container.querySelector(".browser-pane")?.textContent).toContain("The browser isn't running");
  expect(button("Open browser")).toBeDefined();
  // Root's frames stopped with root's view.
  const asked = frames().length;
  await act(async () => new Promise((resolve) => setTimeout(resolve, 150)));
  expect(frames().length).toBe(asked);

  // Scout has no browser at all: nothing to open, nothing of another's shown.
  await act(async () => button("scout").click());
  await settle();
  const pane = container.querySelector(".browser-pane")!;
  expect(shownAgent()).toBe("scout");
  expect(pane.textContent).toContain("No browser");
  expect(button("Open browser")).toBeUndefined();
  expect(pane.querySelector("video, canvas, .browser-chip, [role=tab]")).toBeNull();
  await act(async () => new Promise((resolve) => setTimeout(resolve, 150)));
  expect(frames().length).toBe(asked);
  // Its own close button still closes it.
  await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='Close browser']")!.click());
  expect(container.querySelector(".browser-pane")).toBeNull();
  await act(async () => toggle.click());
  await settle();

  // Back to root: its browser again.
  await act(async () => button("root").click());
  await settle();
  expect(shownAgent()).toBe("root");
  await until(() => frames().length > asked, "root's frames again");
  expect(agentOf(frames().length - 1)).toBe("root");
});

it("names the computer the agent on screen is attached to, and follows it as it moves", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  const devbox = (connection: number) => ({ computer: "devbox", endpoint: "sandbox_host devbox", cwd: "/workspace", connection });
  await snapshot([
    { status: status("root") },
    { status: status("lead", { parent: "root", depth: 1, execution: devbox(1) }) },
  ] as never);
  const pill = () => container.querySelector(".topbar .computer-pill");
  // The root runs on the host itself: nothing to say.
  expect(pill()).toBeNull();

  await act(async () => button("lead").click());
  await settle();
  expect(pill()?.textContent).toBe("devbox");
  expect(pill()?.getAttribute("title")).toContain("in /workspace");

  // Revoked while viewed: still attached, its calls refused.
  await pushUpdate({
    case: "agent",
    value: { agent: "lead", change: { case: "status", value: status("lead", { parent: "root", depth: 1, execution: devbox(3) }) } },
  } as never);
  expect(pill()?.textContent).toBe("devboxdisconnected");
  expect(pill()?.classList.contains("disconnected")).toBe(true);

  // The root attaches too; back on it, its own computer shows.
  await pushUpdate({
    case: "agent",
    value: { agent: "root", change: { case: "status", value: status("root", { execution: devbox(1) }) } },
  } as never);
  await act(async () => button("root").click());
  await settle();
  expect(pill()?.textContent).toBe("devbox");
  expect(pill()?.classList.contains("disconnected")).toBe(false);
});

it("shows on its toggle the state of the viewed agent's browser, and is there when that agent has none", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 204 })));
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot([
    { status: status("root") },
    { status: status("lead", { parent: "root", depth: 1 }) },
    { status: status("scout", { parent: "root", depth: 1 }) },
  ] as never);
  await pushUpdate({
    case: "browsers",
    value: {
      browsers: [
        browserStatus("root", { running: false, tabs: [], activeTab: "" }),
        browserStatus("lead", { control: BrowserControl.HUMAN }),
      ],
    } as never,
  });
  const toggle = () => container.querySelector<HTMLButtonElement>(".browser-toggle-button")!;
  const state = () => [toggle().getAttribute("aria-label"), toggle().title, toggle().querySelector(".browser-dot")?.className ?? null];
  // Root's is not running, whatever lead's is.
  expect(state()).toEqual(["Show browser", "Browser: not running", null]);
  await act(async () => button("lead").click());
  expect(state()).toEqual(["Show browser (you're in control)", "Browser: you're in control", "browser-dot human"]);
  await act(async () => button("scout").click());
  expect(state()).toEqual(["Show browser (scout has none)", "Browser: scout has none", null]);
  // Root's starts: the live dot, while viewing root.
  await act(async () => button("root").click());
  await pushUpdate({
    case: "browsers",
    value: { browsers: [browserStatus("root"), browserStatus("lead", { control: BrowserControl.HUMAN })] } as never,
  });
  expect(state()).toEqual(["Show browser (running)", "Browser: live", "browser-dot"]);
});

it("opens at the width it was left at, within what the window allows, and follows the window across the phone breakpoint", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 204 })));
  const width = window.innerWidth;
  Object.defineProperty(window, "innerWidth", { configurable: true, value: 1600 });
  try {
    localStorage.setItem("bruh-browser-width", "700");
    window.history.replaceState(null, "", "/c/saved");
    sessionStorage.setItem("bruh-browser-open", "1");
    await act(async () => root.render(<App />));
    await settle();
    await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
    await import("./components/browser-pane");
    await pushUpdate({ case: "browsers", value: { browsers: [browserStatus("root", { running: false })] } as never });
    await settle();
    const layout = container.querySelector(".app-layout")!;
    expect(container.querySelector<HTMLElement>(".browser-pane")!.style.width).toBe("700px");
    // Narrower: what the conversation needs comes first.
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 1200 });
    await act(async () => window.dispatchEvent(new Event("resize")));
    expect(container.querySelector<HTMLElement>(".browser-pane")!.style.width).toBe(`${1200 - 264 - 380}px`);
    expect(layout.classList.contains("with-browser")).toBe(true);
    // A phone's width: the same pane, now a sheet over the conversation.
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 800 });
    await act(async () => window.dispatchEvent(new Event("resize")));
    const sheet = container.querySelector<HTMLElement>(".browser-pane")!;
    expect(sheet.classList.contains("is-sheet")).toBe(true);
    expect(sheet.style.width).toBe("");
    expect(layout.classList.contains("with-browser")).toBe(false);
    // And back.
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 1600 });
    await act(async () => window.dispatchEvent(new Event("resize")));
    expect(container.querySelector<HTMLElement>(".browser-pane")!.style.width).toBe("700px");
    expect(layout.classList.contains("with-browser")).toBe(true);
  } finally {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
  }
});

it("hides the pane while another conversation opens, and asks nothing of it with the last one's browsers", async () => {
  const fetch = vi.fn(async (_url: unknown) => new Response(null, { status: 204 }));
  vi.stubGlobal("fetch", fetch);
  vi.mocked(client.listConversations).mockResolvedValue({
    conversations: [
      { id: "saved", title: "First", model: "m", activity: 2n, revision: 1n, cwd: "/fixture" },
      { id: "other", title: "Second", model: "m", activity: 1n, revision: 1n, cwd: "/fixture" },
    ],
  } as never);
  const asked = (id: string) => fetch.mock.calls.some(([url]) => new URL(String(url), "http://host").searchParams.get("conversation") === id);
  try {
    window.history.replaceState(null, "", "/c/saved");
    sessionStorage.setItem("bruh-browser-open", "1");
    await act(async () => root.render(<App />));
    await settle();
    await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
    await import("./components/browser-pane");
    await pushUpdate({ case: "browsers", value: { browsers: [browserStatus("root")] } as never });
    await until(() => asked("saved"), "frames of the first conversation");

    // Both have a root, so the first one's statuses would pass for the second's.
    await act(async () =>
      [...container.querySelectorAll<HTMLButtonElement>(".chat-list .chat-select")].find((b) => b.textContent?.includes("Second"))!.click(),
    );
    expect(container.querySelector(".browser-pane")).toBeNull();
    await act(async () => new Promise((resolve) => setTimeout(resolve, 100)));
    expect(asked("other")).toBe(false);
    expect(live().map((s) => s.id)).toEqual(["other"]);

    // Its own snapshot brings its own browsers.
    await pushUpdate({
      case: "snapshot",
      value: { conversationId: "other", agents: [{ status: status("root") }], browsers: { browsers: [browserStatus("root", { running: false })] } } as never,
    });
    expect(container.querySelector(".browser-pane")?.textContent).toContain("The browser isn't running");
  } finally {
    vi.mocked(client.listConversations).mockResolvedValue({ conversations: [] } as never);
  }
});

it("puts the caret in the composer of a conversation opened from the sidebar", async () => {
  vi.stubGlobal("matchMedia", (query: string) => ({ matches: query === "(pointer: fine)" }));
  vi.mocked(client.listConversations).mockResolvedValue({
    conversations: [
      { id: "saved", title: "First", model: "m", activity: 2n, revision: 1n, cwd: "/fixture" },
      { id: "other", title: "Second", model: "m", activity: 1n, revision: 1n, cwd: "/fixture" },
    ],
  } as never);
  try {
    window.history.replaceState(null, "", "/c/saved");
    await act(async () => root.render(<App />));
    await settle();
    await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
    const row = [...container.querySelectorAll<HTMLButtonElement>(".chat-list .chat-select")].find((b) => b.textContent?.includes("Second"))!;
    await act(async () => {
      row.focus();
      row.click();
    });
    await settle();
    expect(document.activeElement).toBe(container.querySelector(".composer-textarea"));

    // Again on the one already open, after the focus went elsewhere.
    await act(async () => row.focus());
    await act(async () => row.click());
    expect(document.activeElement).toBe(container.querySelector(".composer-textarea"));
  } finally {
    vi.mocked(client.listConversations).mockResolvedValue({ conversations: [] } as never);
  }
});

it("keeps what is typed for the page out of the chat when the phone's sheet opens and control is taken", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => new Response(null, { status: 204 })));
  vi.mocked(binaryClient.browserInput).mockClear();
  const width = window.innerWidth;
  Object.defineProperty(window, "innerWidth", { configurable: true, value: 412 });
  try {
    window.history.replaceState(null, "", "/c/saved");
    await act(async () => root.render(<App />));
    await settle();
    await snapshot([{ status: status("root"), transcript: [cachedMessage("Earlier reply")] }] as never);
    await import("./components/browser-pane");
    await pushUpdate({ case: "browsers", value: { browsers: [browserStatus("root")] } as never });
    // Just typed a message: the composer has the keyboard.
    const composer = container.querySelector<HTMLTextAreaElement>(".composer-textarea")!;
    await act(async () => composer.focus());
    expect(document.activeElement).toBe(composer);

    await act(async () => container.querySelector<HTMLButtonElement>(".browser-toggle-button")!.click());
    await settle();
    expect(container.querySelector(".browser-pane")?.classList.contains("is-sheet")).toBe(true);
    expect(document.activeElement).not.toBe(composer);
    // Behind the sheet nothing takes focus or typing.
    expect(container.querySelector(".main-panel")!.hasAttribute("inert")).toBe(true);
    expect(container.querySelector(".sidebar")!.hasAttribute("inert")).toBe(true);
    expect(composer.closest("[inert]")).not.toBeNull();

    await pushUpdate({ case: "browsers", value: { browsers: [browserStatus("root", { control: BrowserControl.HUMAN })] } as never });
    // A tap into the page's password field brings up the pane's keyboard.
    vi.mocked(binaryClient.browserInput).mockResolvedValueOnce({ editable: true } as never);
    const surface = container.querySelector(".browser-input")!;
    await act(async () => {
      for (const type of ["pointerdown", "pointerup"]) {
        const event = new MouseEvent(type, { bubbles: true, cancelable: true, clientX: 10, clientY: 10 });
        Object.assign(event, { pointerType: "touch", pointerId: 1 });
        surface.dispatchEvent(event);
      }
    });
    await settle();
    await settle();
    const typing = document.activeElement as HTMLTextAreaElement;
    expect(typing.classList.contains("browser-keys")).toBe(true);
    // The phone's keyboard types into whatever has focus.
    await act(async () => {
      typing.value += "SuperSecretPassword!";
      typing.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await settle();
    expect(composer.value).toBe("");
    expect(localStorage.getItem("bruh-draft-saved")).toBeNull();
    const typed = vi.mocked(binaryClient.browserInput).mock.calls.flatMap(([request]) =>
      (request as { events: { kind: { case: string; value: unknown } }[] }).events.map((e) => e.kind),
    );
    expect(typed).toContainEqual({ case: "text", value: "SuperSecretPassword!" });

    // Closed, the chat is the chat again.
    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='Close browser']")!.click());
    expect(container.querySelector(".main-panel")!.hasAttribute("inert")).toBe(false);
  } finally {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
  }
});

it("renders secret approval and unlock prompts above the composer from Watch and dispatches RPCs", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot([{ status: status("root"), transcript: [cachedMessage("Working")] }] as never);
  expect(container.querySelector(".secrets-pill")).toBeNull();

  await pushUpdate({
    case: "secrets",
    value: create(SecretStateSchema, {
      vaults: [{ id: "bw", kind: "bitwarden", state: VaultState.UNLOCKED, reason: "", canUnlockInteractive: false }],
      pendingRequests: [{
        id: "req-approve",
        createdAtMs: 1000n,
        kind: {
          case: "approval",
          value: {
            agent: "root",
            target: { kind: { case: "browser", value: { origin: "https://github.com", tlsVerified: true } } },
            items: [{
              vault: "bw",
              itemId: "gh-1",
              itemName: "GitHub (work)",
              itemKind: SecretItemKind.LOGIN,
              folder: "Work",
              username: "alice@example.com",
              hosts: ["github.com"],
              fields: ["username", "password"],
              originMatch: SecretOriginMatch.MATCHES,
              warnings: [],
            }],
          },
        },
      }],
      activeLeases: [],
    }),
  });

  const pill = container.querySelector<HTMLButtonElement>(".secrets-pill")!;
  expect(pill.textContent).toContain("Secrets · 1");
  const card = container.querySelector(".secret-prompt-card")!;
  expect(card.textContent).toContain("GitHub (work)");
  expect(card.textContent).toContain("Browser · https://github.com");
  expect(card.textContent).toContain("alice@example.com");
  expect(card.textContent).toContain("✓ Matches saved host");

  await act(async () => button("Approve 5m").click());
  expect(client.resolveSecretRequest).toHaveBeenCalledWith({
    conversationId: "saved",
    requestId: "req-approve",
    decision: SecretDecision.APPROVE_LEASE,
    ttlSecs: 300n,
    denyReason: "",
  });

  await pushUpdate({
    case: "secrets",
    value: create(SecretStateSchema, {
      vaults: [{ id: "bw", kind: "bitwarden", state: VaultState.LOCKED, reason: "vault is locked", canUnlockInteractive: true }],
      pendingRequests: [{
        id: "req-unlock",
        createdAtMs: 2000n,
        kind: {
          case: "unlock",
          value: { agent: "child-1", vault: "bw", reason: "Need GitHub login" },
        },
      }],
      activeLeases: [{
        id: "lease-1",
        agent: "root",
        vault: "bw",
        itemId: "gh-1",
        itemName: "GitHub (work)",
        targetLabel: "Browser · https://github.com",
        expiresInSecs: 299n,
        fields: ["password"],
      }],
    }),
  });

  const pwInput = container.querySelector<HTMLInputElement>('.secret-prompt-card input[type="password"]')!;
  expect(pwInput.autocomplete).toBe("off");
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(pwInput, "master-secret");
    pwInput.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => pwInput.form!.requestSubmit());
  expect(client.unlockVault).toHaveBeenCalledWith({
    conversationId: "saved",
    vault: "bw",
    password: "master-secret",
  });
  expect(pwInput.value).toBe("");
  expect(JSON.stringify(localStorage)).not.toContain("master-secret");
  expect(window.location.pathname).toBe("/c/saved");
  expect(JSON.stringify(sessionStorage)).not.toContain("master-secret");
});

it("uploads attachments without the 60 s API timeout signal", async () => {
  vi.mocked(client.send).mockClear();
  const fetch = vi.fn(async (url: unknown, _init?: RequestInit) => {
    const target = String(url);
    if (target === "blob:fixture" || target.startsWith("data:")) {
      return new Response("payload", { status: 200 });
    }
    return new Response(JSON.stringify({ id: "att-1", name: "large.bin", size: 7, image: false }), {
      status: 200,
      headers: { "content-type": "application/json" },
    });
  });
  vi.stubGlobal("fetch", fetch);

  await renderNew();
  await snapshot();

  const input = container.querySelector<HTMLInputElement>('input[type="file"]')!;
  await act(async () => {
    Object.defineProperty(input, "files", {
      value: [new File(["payload"], "large.bin", { type: "application/octet-stream" })],
    });
    input.dispatchEvent(new Event("change", { bubbles: true }));
  });

  const textarea = container.querySelector<HTMLTextAreaElement>("textarea")!;
  await act(async () => {
    textarea.form!.requestSubmit();
  });
  await until(() => vi.mocked(client.send).mock.calls.length > 0, "upload and send");

  const uploadCall = fetch.mock.calls.find(([url]) => String(url).startsWith("/api/uploads?"));
  expect(uploadCall).toBeDefined();
  expect(uploadCall![1]).toEqual(expect.objectContaining({
    method: "POST",
    signal: null,
  }));
  expect(client.send).toHaveBeenCalledWith({
    conversationId: "new-1",
    agent: "",
    text: "",
    attachmentIds: ["att-1"],
  });
});

it("shows streamed text at most every 32ms, and anything else on the next frame", async () => {
  await renderNew();
  await snapshot();
  const text = () => [...container.querySelectorAll(".test-transcript")].map((node) => node.textContent).join("|");
  const push = (change: object) =>
    act(async () => {
      live()[0].push({ case: "agent", value: { agent: "root", change } as never });
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  const runFrames = () =>
    act(async () => {
      const callbacks = [...frames.values()];
      frames.clear();
      for (const callback of callbacks) callback(0);
    });
  // Well after the snapshot's render, then held still.
  let clock = performance.now() + 1_000;
  const now = vi.spyOn(performance, "now").mockImplementation(() => clock);
  try {
    await push({ case: "delta", value: { text: "Hello" } });
    await runFrames();
    expect(text()).toBe("Hello");
    clock += 10;
    // Too soon after the last render: it waits on a timer, not the next frame.
    await push({ case: "delta", value: { text: " world" } });
    await runFrames();
    expect(text()).toBe("Hello");
    // Anything else goes on the next frame, and takes the waiting text with it.
    await push({ case: "status", value: status("root", { state: AgentState.RUNNING }) });
    await runFrames();
    expect(text()).toBe("Hello world");
    await push({ case: "delta", value: { text: "!" } });
    await runFrames();
    expect(text()).toBe("Hello world");
    await act(async () => new Promise((resolve) => setTimeout(resolve, 40)));
    await runFrames();
    expect(text()).toBe("Hello world!");
  } finally {
    now.mockRestore();
  }
});

it("shows reverse 10s switch countdown after 300ms guard, supports Switch now, and follows SWITCHED via replaceState", async () => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date"], shouldAdvanceTime: true });
  let clock = 10_000;
  const now = vi.spyOn(performance, "now").mockImplementation(() => clock);
  const runFrames = () => act(async () => {
    const callbacks = [...frames.values()];
    frames.clear();
    for (const callback of callbacks) callback(0);
  });
  try {
    window.history.replaceState(null, "", "/c/src-chat");
    localStorage.setItem("bruh-draft-src-chat", "carry me");
    await act(async () => root.render(<App />));
    await settle();
    await snapshot([
      { status: status("root"), transcript: [] },
    ] as never);
    // Push CLOSING update with 2 background jobs and 10 s remaining.
    await pushUpdate({
      case: "sessionSwitch",
      value: create(SessionSwitchSchema, {
        state: SessionSwitchState.CLOSING,
        targetConversationId: "dst-chat",
        targetLabel: "Auth refactor",
        remainingMs: 10_000n,
        totalMs: 10_000n,
        processes: 2,
        activeAgents: 0,
      }),
    });
    await runFrames();
    // Before 300 ms flicker guard: banner stays hidden.
    clock += 150;
    await act(async () => { vi.advanceTimersByTime(150); });
    expect(container.querySelector(".session-switch-banner")).toBeNull();
    // After 300 ms: reverse countdown appears with job count and Switch now button.
    clock += 250;
    await act(async () => { vi.advanceTimersByTime(250); });
    const banner = container.querySelector(".session-switch-banner");
    expect(banner?.textContent).toContain("Switching to Auth refactor");
    expect(banner?.textContent).toContain("2 background jobs");
    expect(banner?.textContent).toContain("(10s)");
    // Advance 3 seconds -> counts down to 7s.
    clock += 3_000;
    await act(async () => { vi.advanceTimersByTime(3_000); });
    expect(container.querySelector(".session-switch-banner")?.textContent).toContain("(7s)");
    // Clicking Switch now calls client.forceSwitch.
    const btn = container.querySelector<HTMLButtonElement>(".session-switch-banner button");
    expect(btn?.textContent).toBe("Switch now");
    await act(async () => { btn?.click(); });
    expect(client.forceSwitch).toHaveBeenCalledWith({ conversationId: "src-chat" });
    // Terminal SWITCHED navigates to /c/dst-chat via replaceState, carries draft, and watches dst-chat.
    const replaceSpy = vi.spyOn(window.history, "replaceState");
    await pushUpdate({
      case: "sessionSwitch",
      value: create(SessionSwitchSchema, {
        state: SessionSwitchState.SWITCHED,
        targetConversationId: "dst-chat",
        targetLabel: "Auth refactor",
      }),
    });
    await settle();
    expect(window.location.pathname).toBe("/c/dst-chat");
    expect(replaceSpy).toHaveBeenCalled();
    expect(localStorage.getItem("bruh-draft-dst-chat")).toBe("carry me");
    expect(live().map((s) => s.id)).toEqual(["dst-chat"]);
    replaceSpy.mockRestore();
  } finally {
    now.mockRestore();
    vi.useRealTimers();
  }
});

/** A key pressed, on the page or on `target`; the event says whether anything took it. */
function pressKey(init: KeyboardEventInit, target: EventTarget = document) {
  const event = new KeyboardEvent("keydown", { bubbles: true, cancelable: true, ...init });
  act(() => {
    target.dispatchEvent(event);
  });
  return event;
}
/** Types into a controlled input, as the browser does. */
async function typeInto(input: HTMLInputElement, value: string) {
  const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
  await act(async () => {
    set.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}
const sidebarEl = () => container.querySelector(".sidebar")!;
const pageEl = () => container.querySelector(".main-panel")!;
const searchBox = () => container.querySelector<HTMLInputElement>('[aria-label="Search conversations"]')!;

it("opens the sidebar's search with Ctrl+K, but leaves the key to dialogs, menus, input methods and held keys", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot();
  const layout = container.querySelector(".app-layout")!;
  await act(async () => container.querySelector<HTMLButtonElement>('[aria-label="Collapse sidebar"]')!.click());
  // Shut, it is out of Tab's reach.
  expect(layout.classList.contains("sidebar-hidden")).toBe(true);
  expect(sidebarEl().hasAttribute("inert")).toBe(true);
  const dialog = document.body.appendChild(document.createElement("div"));
  dialog.setAttribute("role", "dialog");
  expect(pressKey({ key: "k", ctrlKey: true }).defaultPrevented).toBe(false);
  dialog.setAttribute("role", "menu");
  expect(pressKey({ key: "k", ctrlKey: true }).defaultPrevented).toBe(false);
  dialog.remove();
  expect(pressKey({ key: "k", ctrlKey: true, isComposing: true }).defaultPrevented).toBe(false);
  expect(pressKey({ key: "k", ctrlKey: true, repeat: true }).defaultPrevented).toBe(false);
  expect(pressKey({ key: "K", ctrlKey: true, shiftKey: true }).defaultPrevented).toBe(false);
  expect(layout.classList.contains("sidebar-hidden")).toBe(true);
  expect(pressKey({ key: "k", metaKey: true }).defaultPrevented).toBe(true);
  expect(layout.classList.contains("sidebar-hidden")).toBe(false);
  expect(sidebarEl().hasAttribute("inert")).toBe(false);
  expect(document.activeElement).toBe(searchBox());
});

it("leaves shortcuts and device discovery off the sign-in screen", async () => {
  vi.mocked(client.getAccount).mockRejectedValueOnce(new ConnectError("Sign in", Code.Unauthenticated));
  const fetch = vi.fn(async () => Response.json({ devices: [] }));
  vi.stubGlobal("fetch", fetch);
  await act(async () => root.render(<App />));
  await settle();
  expect(container.querySelector("#access-key")).not.toBeNull();
  expect(pressKey({ key: "k", ctrlKey: true }).defaultPrevented).toBe(false);
  expect(pressKey({ key: "O", ctrlKey: true, shiftKey: true }).defaultPrevented).toBe(false);
  expect(rpc.created).toBe(0);
  expect(fetch).not.toHaveBeenCalled();
});

it("does not start a second conversation while Ctrl+Shift+O's first request is pending", async () => {
  await act(async () => root.render(<App />));
  await settle();
  let finish!: () => void;
  const create = vi.mocked(client.createConversation).mockClear().mockImplementationOnce(() =>
    new Promise(resolve => { finish = () => resolve({ id: "pending" } as never); }),
  );
  const shortcut = { key: "O", ctrlKey: true, shiftKey: true };
  pressKey(shortcut);
  pressKey(shortcut);
  expect(create).toHaveBeenCalledTimes(1);
  await act(async () => finish());
});

it("does not start a conversation from Ctrl+Shift+O on repeat or behind a dialog", async () => {
  await act(async () => root.render(<App />));
  await settle();
  expect(pressKey({ key: "O", ctrlKey: true, shiftKey: true, repeat: true }).defaultPrevented).toBe(false);
  const dialog = document.body.appendChild(document.createElement("div"));
  dialog.setAttribute("role", "dialog");
  expect(pressKey({ key: "O", ctrlKey: true, shiftKey: true }).defaultPrevented).toBe(false);
  dialog.remove();
  expect(rpc.created).toBe(0);
  expect(pressKey({ key: "O", ctrlKey: true, shiftKey: true }).defaultPrevented).toBe(true);
  await settle();
  expect(rpc.created).toBe(1);
});

it("moves from the search to the first result with Down, opens it with Enter once something is typed, and clears with Escape", async () => {
  window.history.replaceState(null, "", "/c/saved");
  vi.mocked(client.listConversations).mockResolvedValue({ conversations: [
    summary("a", "Alpha notes", 3n), summary("b", "Beta plan", 2n), summary("c", "Alpha budget", 1n),
  ] } as never);
  try {
    await act(async () => root.render(<App />));
    await settle();
    await snapshot();
    const search = searchBox();
    await typeInto(search, "alpha");
    expect(listTitles()).toEqual(["Alpha notes", "Alpha budget"]);
    const rows = () => [...container.querySelectorAll<HTMLButtonElement>(".chat-list .chat-select")];
    // Only the row last used takes Tab; the arrows do the rest.
    expect(rows().map((row) => row.tabIndex)).toEqual([0, -1]);
    act(() => search.focus());
    expect(pressKey({ key: "ArrowDown", isComposing: true }, search).defaultPrevented).toBe(false);
    expect(pressKey({ key: "ArrowDown" }, search).defaultPrevented).toBe(true);
    expect(document.activeElement).toBe(rows()[0]);
    pressKey({ key: "ArrowDown" }, rows()[0]);
    expect(document.activeElement).toBe(rows()[1]);
    expect(rows().map((row) => row.tabIndex)).toEqual([-1, 0]);
    pressKey({ key: "ArrowUp" }, rows()[1]);
    pressKey({ key: "ArrowUp" }, rows()[0]);
    expect(document.activeElement).toBe(search);
    // Spaces are not a search: Enter opens nothing, and the list stays whole.
    await typeInto(search, "   ");
    expect(listTitles()).toEqual(["Alpha notes", "Beta plan", "Alpha budget"]);
    expect(pressKey({ key: "Enter" }, search).defaultPrevented).toBe(false);
    expect(live().map((s) => s.id)).toEqual(["saved"]);
    await typeInto(search, "budget");
    expect(pressKey({ key: "Enter", isComposing: true }, search).defaultPrevented).toBe(false);
    expect(pressKey({ key: "Enter" }, search).defaultPrevented).toBe(true);
    await settle();
    expect(live().map((s) => s.id)).toEqual(["c"]);
    expect(window.location.pathname).toBe("/c/c");
    expect(pressKey({ key: "Escape" }, search).defaultPrevented).toBe(true);
    expect(search.value).toBe("");
  } finally {
    vi.mocked(client.listConversations).mockResolvedValue({ conversations: [] } as never);
  }
});

it("puts Home's heading in the app bar too", async () => {
  await act(async () => root.render(<App />));
  await settle();
  expect(container.querySelector(".app-bar .app-bar-page .home-topbar .topbar-title")?.textContent).toBe("Home");
  expect(container.querySelector(".home-panel .topbar")).toBeNull();
});

it("puts the brand, the sidebar's toggle and the conversation's heading in one bar across the top", async () => {
  await renderNew();
  await snapshot([{ status: status("root") }], "Tune the reader", 1n);
  const bar = container.querySelector(".app-bar")!;
  const layout = container.querySelector(".app-layout")!;
  // The heading is in the bar, not in the page below it.
  expect(bar.querySelector(".app-bar-page .topbar-title")?.textContent).toBe("Tune the reader");
  expect(pageEl().querySelector(".topbar")).toBeNull();
  // On a wide screen the sidebar has no brand row; the bar has it.
  expect(bar.querySelector('.app-brand .wordmark[title="Home"]')).not.toBeNull();
  expect(sidebarEl().querySelector(".sidebar-brand")).toBeNull();
  // Collapsed, the brand and the toggle stay in the bar; the toggle reopens it.
  await act(async () => bar.querySelector<HTMLButtonElement>("[aria-label='Collapse sidebar']")!.click());
  expect(layout.classList.contains("sidebar-hidden")).toBe(true);
  expect(bar.querySelector(".app-brand .wordmark")).not.toBeNull();
  const open = bar.querySelector<HTMLButtonElement>(".app-brand [aria-label='Open sidebar']")!;
  expect(open.getAttribute("aria-expanded")).toBe("false");
  await act(async () => open.click());
  expect(layout.classList.contains("sidebar-hidden")).toBe(false);
});

it("keeps what a phone's open drawer covers out of Tab's reach, and closes it with Escape once the search is clear", async () => {
  const width = window.innerWidth;
  Object.defineProperty(window, "innerWidth", { configurable: true, value: 600 });
  try {
    window.history.replaceState(null, "", "/c/saved");
    await act(async () => root.render(<App />));
    await settle();
    await snapshot();
    const layout = container.querySelector(".app-layout")!;
    // Shut: the page is whole, the drawer unreachable.
    expect(layout.classList.contains("sidebar-hidden")).toBe(true);
    expect(sidebarEl().hasAttribute("inert")).toBe(true);
    expect(pageEl().hasAttribute("inert")).toBe(false);
    expect(container.querySelector(".app-bar")!.hasAttribute("inert")).toBe(false);
    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='Open sidebar']")!.click());
    expect(sidebarEl().hasAttribute("inert")).toBe(false);
    expect(pageEl().hasAttribute("inert")).toBe(true);
    // So is the app bar, with the conversation's heading in it.
    expect(container.querySelector(".app-bar")!.hasAttribute("inert")).toBe(true);
    // The drawer brings its own brand row and close; the bar's button opens.
    expect(sidebarEl().querySelector(".sidebar-brand [aria-label='Collapse sidebar']")).not.toBeNull();
    expect(container.querySelector(".app-bar [aria-label='Open sidebar']")).not.toBeNull();
    await typeInto(searchBox(), "x");
    // The first Escape clears the search; the drawer stays.
    expect(pressKey({ key: "Escape" }, searchBox()).defaultPrevented).toBe(true);
    expect(searchBox().value).toBe("");
    expect(layout.classList.contains("sidebar-hidden")).toBe(false);
    pressKey({ key: "Escape" }, searchBox());
    expect(layout.classList.contains("sidebar-hidden")).toBe(true);
    expect(sidebarEl().hasAttribute("inert")).toBe(true);
    expect(pageEl().hasAttribute("inert")).toBe(false);
    // Model settings closes it, so that the picker is not opened under it.
    vi.mocked(client.getModelInfo).mockResolvedValue(create(GetModelInfoResponseSchema, { defaultModel: "mock-1", models: ["mock-1"] }) as never);
    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='Open sidebar']")!.click());
    await act(async () => button("Model settings").click());
    expect(layout.classList.contains("sidebar-hidden")).toBe(true);
    expect(pageEl().hasAttribute("inert")).toBe(false);
    expect(document.querySelector(".model-popover")).not.toBeNull();
    // And on a wide screen an open sidebar leaves the page alone.
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
    await act(async () => window.dispatchEvent(new Event("resize")));
    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='Open sidebar']")?.click());
    expect(pageEl().hasAttribute("inert")).toBe(false);
  } finally {
    Object.defineProperty(window, "innerWidth", { configurable: true, value: width });
  }
});

it("offers Model settings in the workspace menu only where there is a model picker", async () => {
  await act(async () => root.render(<App />));
  await settle();
  const items = () => [...container.querySelectorAll('[role="menuitem"]')].map((item) => item.textContent);
  expect(items().some((text) => text?.includes("Model settings"))).toBe(false);
  expect(items().some((text) => text?.includes("Sign out"))).toBe(true);
  await act(async () => button("New conversation").click());
  await settle();
  expect(button("Model settings").disabled).toBe(true);
  await snapshot();
  expect(button("Model settings").disabled).toBe(false);
  const menu = container.querySelector<HTMLButtonElement>('[aria-label="Workspace menu"]')!;
  vi.mocked(client.getModelInfo).mockResolvedValue(create(GetModelInfoResponseSchema, { defaultModel: "mock-1", models: ["mock-1"] }));
  await act(async () => button("Model settings").click());
  expect(document.querySelector(".model-popover")).not.toBeNull();
  expect(document.activeElement).not.toBe(menu);
  // From the workspace menu it still grows from the composer's model button.
  const modelButton = container.querySelector(".effort-button");
  expect(modelButton).not.toBeNull();
  expect(anchors.at(-1)?.current).toBe(modelButton);
});

it("tells a new conversation's project by its name, not by a line that moves the sidebar", async () => {
  vi.mocked(client.listConversations).mockResolvedValue({ conversations: [
    { id: "a", title: "Tune the reader", model: "m", activity: 2n, revision: 1n, cwd: "/p/demo-db" },
  ] } as never);
  try {
    await act(async () => root.render(<App />));
    await settle();
    const cta = () => container.querySelector<HTMLButtonElement>(".new-chat")!;
    expect(cta().children).toHaveLength(3);
    expect(cta().title).toBe("New conversation in /fixture");
    await act(async () => container.querySelector<HTMLButtonElement>('.tile[title="/p/demo-db"]')!.click());
    await settle();
    // Same parts, same text on screen; the project is in the name and the tooltip.
    expect(cta().children).toHaveLength(3);
    expect(cta().querySelector(".new-chat-text")!.childNodes[0].textContent).toBe("New conversation");
    expect(cta().querySelector(".sr-only")?.textContent).toBe(" in demo-db");
    expect(cta().title).toBe("New conversation in /p/demo-db");
  } finally {
    vi.mocked(client.listConversations).mockResolvedValue({ conversations: [] } as never);
  }
});

it("draws the typed panel from the snapshot and replaces its sections on Watch updates", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  const panel = create(PanelSchema, { sections: [
    { id: "plan", agent: "root", title: "Release plan", updatedAt: BigInt(Date.now() - 90 * 60_000), badge: { text: "On track", tone: Tone.GOOD }, blocks: [
      { kind: { case: "checklist", value: { items: [{ text: "Run tests", state: StepState.DONE, note: "Passed" }] } } },
      { kind: { case: "progress", value: { label: "Jobs", value: 3, max: 4, tone: Tone.WARN } } },
      { kind: { case: "stats", value: { items: [{ label: "Passed", value: "3" }] } } },
      { kind: { case: "fields", value: { rows: [{ label: "Branch", value: "main", mono: true }] } } },
      { kind: { case: "list", value: { items: [{ text: "**CI** is ready", tone: Tone.INFO }] } } },
      { kind: { case: "text", value: { text: "Check `main` and <b>ship</b>" } } },
      { kind: { case: "table", value: { columns: ["Result"], rows: [{ cells: ["4"] }], align: [Align.RIGHT] } } },
    ] },
    { id: "findings", agent: "tests", title: "Findings" },
  ] });
  await pushUpdate({ case: "snapshot", value: create(SnapshotSchema, { conversationId: "saved", agents: [{ status: status("root") }], panel }) });
  const side = container.querySelector(".side-panel")!;
  const titles = () => [...side.querySelectorAll(".sp-section:not(.sp-agents) .sp-section-title")].map((node) => node.textContent);
  expect(titles()).toEqual(["Release plan", "Findings"]);
  expect(side.querySelector(".sp-section:not(.sp-agents) .sp-section-meta")?.textContent).toBe("root · 1h");
  expect(side.querySelector(".sp-badge.good")?.textContent).toBe("On track");
  expect(side.querySelector('[aria-label="1 of 1 done"] .done .sp-step-note')?.textContent).toBe("Passed");
  expect(side.querySelector('.sp-progress.warn [role="progressbar"]')?.getAttribute("aria-valuenow")).toBe("3");
  expect(side.querySelector(".sp-stat .v")?.textContent).toBe("3");
  expect(side.querySelector(".sp-fields .mono")?.textContent).toBe("main");
  expect(side.querySelector(".sp-list .info strong")?.textContent).toBe("CI");
  expect(side.querySelector(".sp-text code")?.textContent).toBe("main");
  expect(side.querySelector(".sp-text")?.textContent).toBe("Check main and <b>ship</b>");
  expect(side.querySelector(".sp-text b")).toBeNull();
  expect(side.querySelector(".sp-table td.r")?.textContent).toBe("4");

  // A newer host's unknown oneof case decodes as unset and adds no UI.
  const update = fromJson(PanelSchema, { sections: [{ id: "plan", agent: "root", title: "Complete", blocks: [
    { futureBlock: { text: "ignored" } },
    { text: { text: "Shipped" } },
  ] }] }, { ignoreUnknownFields: true });
  await pushUpdate({ case: "panel", value: update });
  expect(titles()).toEqual(["Complete"]);
  expect([...side.querySelectorAll(".sp-blocks > *")].map((node) => node.textContent)).toEqual(["Shipped"]);
  await pushUpdate({ case: "panel", value: create(PanelSchema) });
  expect(titles()).toEqual([]);
});

it("posts typed panel widget data unchanged, updates the same frame and notices unavailable input", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot();
  const id = "12345678-abcd-4321-9876-123456789abc";
  const fetchWidget = vi.fn(async () => Response.json({ id, title: "Definition" }));
  vi.stubGlobal("fetch", fetchWidget);
  const updateWidget = (data?: JsonObject) => pushUpdate({ case: "panel", value: fromJson(PanelSchema, {
    sections: [{ id: "stats", agent: "root", title: "Stats", blocks: [{ widget: { id, title: "Stats", ...(data === undefined ? {} : { data }) } }] }],
  }) });
  const data = { ["__proto__"]: { count: 7 }, constructor: "value", entries: [null, { ["__proto__"]: true, prototype: "<b>" }] };
  await updateWidget(data);
  const frame = container.querySelector<HTMLIFrameElement>(".sp-widget iframe")!;
  expect(frame.getAttribute("src")).toBe(`/api/widgets/${id}/frame`);
  expect(frame.getAttribute("sandbox")).toBe("allow-scripts");
  const post = vi.spyOn(frame.contentWindow!, "postMessage").mockImplementation(() => {});
  await act(async () => window.dispatchEvent(new MessageEvent("message", { source: frame.contentWindow, data: { type: "bruh-widget:ready" } })));
  expect(post).toHaveBeenCalledExactlyOnceWith({ type: "bruh-widget:input", data }, "*");
  const posted = post.mock.calls[0][0].data;
  expect(Object.hasOwn(posted, "__proto__")).toBe(true);
  expect(Object.getPrototypeOf(posted)).toBe(Object.prototype);

  const reordered = { entries: [null, { prototype: "<b>", ["__proto__"]: true }], constructor: "value", ["__proto__"]: { count: 7 } };
  await updateWidget(reordered);
  expect(post).toHaveBeenCalledTimes(1);

  const changedKey = { ...reordered, ["__proto__"]: { count: 8 } };
  await updateWidget(changedKey);
  expect(post).toHaveBeenLastCalledWith({ type: "bruh-widget:input", data: changedKey }, "*");

  const next = { ...changedKey, entries: changedKey.entries.toReversed() };
  await updateWidget(next);
  expect(container.querySelector(".sp-widget iframe")).toBe(frame);
  expect(post).toHaveBeenLastCalledWith({ type: "bruh-widget:input", data: next }, "*");
  expect(fetchWidget).toHaveBeenCalledTimes(1);

  await updateWidget();
  expect(container.querySelector(".sp-widget iframe")).toBeNull();
  expect(container.querySelector('.sp-widget [role="alert"]')?.textContent).toBe("Widget unavailable.");
  expect(post).toHaveBeenCalledTimes(3);
});

it("lists the root's tasks in the session panel below the agents, and streams one's output when opened", async () => {
  window.history.replaceState(null, "", "/c/saved");
  await act(async () => root.render(<App />));
  await settle();
  await snapshot();
  await pushUpdate({
    case: "taskList",
    value: { tasks: [{ id: 1n, tool: "bash", args: '{"command":"cargo build","background":true}', state: 2, elapsedMs: 3_000n }], omitted: 0n },
  } as never);
  const panel = container.querySelector(".side-panel")!;
  // Below the agents, and nowhere in the top bar; the panel has no heading of its own.
  const sections = [...panel.querySelectorAll(".sp-scroll > section")].map((s) => s.className);
  expect(sections[0]).toContain("sp-agents");
  expect(sections[1]).toContain("sp-tasks");
  expect(container.querySelector(".tasks-pill")).toBeNull();
  expect(panel.textContent).not.toContain("Session");
  expect(panel.textContent).not.toContain("Nothing published yet");
  expect(panel.querySelector(".task-command")?.textContent).toBe("cargo build");

  await act(async () => panel.querySelector<HTMLButtonElement>(".task-summary")!.click());
  await settle();
  expect(client.watchTaskOutput).toHaveBeenCalledWith(
    { conversationId: "saved", taskId: 1n, from: 0n },
    expect.objectContaining({ signal: expect.any(AbortSignal) }),
  );
  const runs = [...panel.querySelectorAll(".task-output-run")].map((run) => [run.className, run.textContent]);
  expect(runs).toEqual([
    ["task-output-run out", "compiling"],
    ["task-output-run err", "warning: x"],
  ]);
});
