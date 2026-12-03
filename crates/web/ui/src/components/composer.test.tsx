// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { create } from "@bufbuild/protobuf";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AgentStatusSchema } from "@/gen/bruh/web/v1/web_pb";
import { Composer, type ComposerProps } from "./composer";

let root: Root;
let container: HTMLDivElement;

beforeEach(() => {
  sessionStorage.clear();
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("ResizeObserver", class {
    observe() {}
    unobserve() {}
    disconnect() {}
  });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

function props(): ComposerProps {
  return {
    draftKey: "composer-test",
    agent: null,
    busy: false,
    loading: false,
    ready: true,
    effort: "xhigh",
    status: create(AgentStatusSchema, {
      contextTokens: 32000n,
      contextWindow: 128000n,
    }),
    connected: true,
    maxFileSize: 20 * 1024 * 1024,
    suggestion: { text: "", sequence: 0 },
    onSend: vi.fn(async () => {}),
    onStop: vi.fn(),
    onError: vi.fn(),
    onSettings: vi.fn(),
  };
}

it.each([true, false])("groups measured=%s context immediately after reasoning, separate from Send", async (measured) => {
  const options = props();
  if (!measured) options.status = undefined;
  await act(async () => root.render(<Composer {...options} />));

  const settings = container.querySelector(".composer-settings")!;
  const reasoning = settings.querySelector<HTMLButtonElement>(".effort-button")!;
  const usage = settings.querySelector(measured ? ".context-trigger" : ".context-unknown")!;
  expect(reasoning.nextElementSibling).toBe(usage);
  expect(usage.textContent).toBe(measured ? "25%" : "—");
  const actions = container.querySelector(".composer-actions")!;
  expect(actions.querySelector(".send-button")).not.toBeNull();
  expect(actions.querySelector(".context-trigger, .context-unknown")).toBeNull();
  await act(async () => reasoning.click());
  expect(options.onSettings).toHaveBeenCalledOnce();
});

it("keeps Stop and add-to-turn Send distinct while a response is running", async () => {
  const options = { ...props(), busy: true };
  sessionStorage.setItem("bruh-draft-composer-test", "One more thing");
  await act(async () => root.render(<Composer {...options} />));
  const actions = container.querySelector(".composer-actions")!;
  const stop = actions.querySelector<HTMLButtonElement>(".stop-button")!;
  const send = actions.querySelector<HTMLButtonElement>(".send-button")!;
  expect(stop.type).toBe("button");
  expect(stop.getAttribute("aria-label")).toBe("Stop response");
  expect(send.type).toBe("submit");
  expect(send.getAttribute("aria-label")).toBe("Add to the running turn");
  expect(send.disabled).toBe(false);

  await act(async () => stop.click());
  expect(options.onStop).toHaveBeenCalledOnce();
  expect(options.onSend).not.toHaveBeenCalled();
  await act(async () => send.click());
  expect(options.onSend).toHaveBeenCalledWith({ text: "One more thing", files: [] });
  expect(options.onStop).toHaveBeenCalledOnce();
  expect(options.onError).not.toHaveBeenCalled();
});

it("shows restore progress before connecting and keeps the draft editable until ready", async () => {
  const options = props();
  sessionStorage.setItem("bruh-draft-composer-test", "Keep this draft");
  await act(async () => root.render(<Composer {...options} loading ready={false} connected={false} />));
  const textarea = container.querySelector<HTMLTextAreaElement>("textarea")!;
  const send = container.querySelector<HTMLButtonElement>(".send-button")!;
  expect(textarea.value).toBe("Keep this draft");
  expect(textarea.readOnly).toBe(false);
  expect(textarea.placeholder).toBe("Loading messages…");
  expect(container.querySelector(".composer")!.getAttribute("aria-busy")).toBe("true");
  expect(send.disabled).toBe(true);
  expect(send.querySelector(".animate-spin")).not.toBeNull();

  await act(async () => root.render(<Composer {...options} />));
  expect(textarea.value).toBe("Keep this draft");
  expect(textarea.placeholder).toBe("Ask anything, or drop a file…");
  expect(container.querySelector(".composer")!.getAttribute("aria-busy")).toBe("false");
  expect(send.disabled).toBe(false);
  expect(send.querySelector(".animate-spin")).toBeNull();

  await act(async () => root.render(<Composer {...options} ready={false} connected={false} />));
  expect(textarea.value).toBe("Keep this draft");
  expect(textarea.placeholder).toBe("Reconnect to continue…");
  expect(send.disabled).toBe(true);
  expect(send.querySelector(".animate-spin")).toBeNull();
});

it.each([
  { connected: true, ready: true, draft: "" },
  { connected: false, ready: true, draft: "Keep this draft" },
  { connected: true, ready: false, draft: "Keep this draft" },
])("keeps Send disabled with connected=$connected, ready=$ready and draft='$draft'", async ({ connected, ready, draft }) => {
  sessionStorage.setItem("bruh-draft-composer-test", draft);
  await act(async () => root.render(<Composer {...props()} connected={connected} ready={ready} />));
  expect(container.querySelector<HTMLButtonElement>(".send-button")!.disabled).toBe(true);
});

it("says recorded browser steps go with the message, which may then be empty", async () => {
  const options = props();
  const browser = { steps: 3, human: false, onDiscard: vi.fn(), onRelease: vi.fn() };
  await act(async () => root.render(<Composer {...options} browser={browser} />));
  const chip = container.querySelector(".browser-steps-chip")!;
  expect(chip.textContent).toContain("Browser activity · 3 steps will be sent with your message");
  expect(chip.querySelector(".text-button")).toBeNull();
  const send = container.querySelector<HTMLButtonElement>(".send-button")!;
  expect(send.disabled).toBe(false);
  await act(async () => chip.querySelector<HTMLButtonElement>("[aria-label='Discard recorded browser steps']")!.click());
  expect(browser.onDiscard).toHaveBeenCalledOnce();
  await act(async () => send.click());
  expect(options.onSend).toHaveBeenCalledWith({ text: "", files: [] });

  // Still in control: offers to hand the browser back.
  await act(async () => root.render(<Composer {...options} browser={{ ...browser, steps: 1, human: true }} />));
  expect(container.querySelector(".browser-steps-chip")!.textContent).toContain("1 step will be sent");
  await act(async () => container.querySelector<HTMLButtonElement>(".browser-steps-chip .text-button")!.click());
  expect(browser.onRelease).toHaveBeenCalledOnce();

  await act(async () => root.render(<Composer {...options} browser={{ ...browser, steps: 0 }} />));
  expect(container.querySelector(".browser-steps-chip")).toBeNull();
  expect(container.querySelector<HTMLButtonElement>(".send-button")!.disabled).toBe(true);
});
