// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { DictationHandlers } from "@/lib/dictation";
import { Composer, type ComposerProps } from "./composer";

const sessions: FakeDictation[] = [];
let unavailable: string | null = null;

class FakeDictation {
  started = false;
  stopped = false;
  cancelled = false;
  resumed = 0;
  nudged = 0;
  resumeAudio() {
    this.resumed++;
  }
  nudge() {
    this.nudged++;
  }
  constructor(public handlers: DictationHandlers) {
    sessions.push(this);
  }
  async start() {
    this.started = true;
  }
  stop() {
    this.stopped = true;
  }
  cancel() {
    this.cancelled = true;
  }
}

vi.mock("@/lib/dictation", () => ({
  Dictation: class {
    constructor(handlers: DictationHandlers) {
      return new FakeDictation(handlers);
    }
  },
  dictationUnavailable: () => unavailable,
}));

let root: Root;
let container: HTMLDivElement;

beforeEach(() => {
  sessions.length = 0;
  unavailable = null;
  localStorage.clear();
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
    draftKey: "dictation-test",
    agent: null,
    busy: false,
    loading: false,
    ready: true,
    effort: "high",
    status: undefined,
    connected: true,
    maxFileSize: 1024,
    suggestion: { text: "", sequence: 0 },
    onSend: vi.fn(async () => {}),
    onStop: vi.fn(),
    onError: vi.fn(),
    onSettings: vi.fn(),
  };
}

const box = () => container.querySelector<HTMLTextAreaElement>("textarea")!;
const mic = () => container.querySelector<HTMLButtonElement>(".mic-button")!;

it("puts dictated text at the caret, replacing itself until it is final", async () => {
  localStorage.setItem("bruh-draft-dictation-test", "Fix this please");
  await act(async () => root.render(<Composer {...props()} />));
  box().setSelectionRange("Fix this".length, "Fix this".length);
  await act(async () => mic().click());
  const [session] = sessions;
  expect(session.started).toBe(true);
  expect(box().readOnly).toBe(true);
  // Not red until audio actually flows.
  expect(mic().classList.contains("starting")).toBe(true);
  await act(async () => session.handlers.onAudio?.());
  expect(mic().classList.contains("listening")).toBe(true);

  await act(async () => session.handlers.onText("", "und"));
  expect(box().value).toBe("Fix this und please");
  await act(async () => session.handlers.onText("und dann", "den Test"));
  expect(box().value).toBe("Fix this und dann den Test please");

  await act(async () => mic().click());
  expect(session.stopped).toBe(true);
  expect(mic().classList.contains("finishing")).toBe(true);
  await act(async () => session.handlers.onDone("und dann den Test."));
  expect(box().value).toBe("Fix this und dann den Test. please");
  expect(box().readOnly).toBe(false);
  expect(localStorage.getItem("bruh-draft-dictation-test")).toBe("Fix this und dann den Test. please");
});

it("sends once the final text is in when Enter stops the dictation", async () => {
  const options = props();
  await act(async () => root.render(<Composer {...options} />));
  await act(async () => mic().click());
  const [session] = sessions;
  await act(async () => session.handlers.onText("Run the", "tests"));
  await act(async () =>
    box().dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })),
  );
  expect(session.stopped).toBe(true);
  expect(options.onSend).not.toHaveBeenCalled();
  await act(async () => session.handlers.onDone("Run the tests."));
  expect(options.onSend).toHaveBeenCalledOnce();
  expect(vi.mocked(options.onSend).mock.calls[0][0].text).toBe("Run the tests.");
});

it("Send while dictating stops first and sends the final text, not the live guess", async () => {
  const options = props();
  await act(async () => root.render(<Composer {...options} />));
  await act(async () => mic().click());
  const [session] = sessions;
  await act(async () => session.handlers.onText("Bitte", "teste das"));
  const send = container.querySelector<HTMLButtonElement>(".send-button")!;
  await act(async () => send.click());
  expect(session.stopped).toBe(true);
  expect(options.onSend).not.toHaveBeenCalled();
  expect(box().value).toBe("Bitte teste das");
  await act(async () => session.handlers.onDone("Bitte teste das."));
  expect(options.onSend).toHaveBeenCalledOnce();
  expect(vi.mocked(options.onSend).mock.calls[0][0].text).toBe("Bitte teste das.");
});

it("a browser that waits for another tap gets it from the microphone button", async () => {
  await act(async () => root.render(<Composer {...props()} />));
  await act(async () => mic().click());
  const [session] = sessions;
  await act(async () => session.handlers.onStalled?.());
  expect(mic().classList.contains("stalled")).toBe(true);
  expect(mic().textContent).toContain("Tap to start");
  await act(async () => mic().click());
  expect(session.resumed).toBe(1);
  expect(session.stopped).toBe(false);
  await act(async () => session.handlers.onAudio?.());
  expect(mic().classList.contains("listening")).toBe(true);
});

const pointer = (type: string) =>
  act(async () => {
    mic().dispatchEvent(new MouseEvent(type, { bubbles: true, cancelable: true, button: 0 }));
  });

it("a short tap starts a dictation that keeps listening; the next tap stops it", async () => {
  vi.useFakeTimers();
  const options = props();
  await act(async () => root.render(<Composer {...options} />));
  await pointer("pointerdown");
  await act(async () => vi.advanceTimersByTime(120));
  await pointer("pointerup");
  const [session] = sessions;
  expect(session.started).toBe(true);
  expect(session.nudged).toBe(1);
  expect(session.stopped).toBe(false);
  await act(async () => vi.advanceTimersByTime(3000));
  expect(session.stopped).toBe(false);
  await pointer("pointerdown");
  await pointer("pointerup");
  expect(session.stopped).toBe(true);
  await act(async () => session.handlers.onDone("Hallo."));
  expect(options.onSend).not.toHaveBeenCalled();
  vi.useRealTimers();
});

it("holding the microphone is push-to-talk: release stops and sends", async () => {
  vi.useFakeTimers();
  const options = props();
  await act(async () => root.render(<Composer {...options} />));
  await pointer("pointerdown");
  await act(async () => vi.advanceTimersByTime(800));
  expect(mic().textContent).toContain("Release to send");
  const [session] = sessions;
  await act(async () => session.handlers.onText("Teste", "das"));
  await pointer("pointerup");
  expect(session.stopped).toBe(true);
  expect(mic().textContent).not.toContain("Release to send");
  vi.useRealTimers();
  await act(async () => session.handlers.onDone("Teste das."));
  expect(options.onSend).toHaveBeenCalledOnce();
  expect(vi.mocked(options.onSend).mock.calls[0][0].text).toBe("Teste das.");
});

it("a held press the system takes away keeps the text without sending", async () => {
  vi.useFakeTimers();
  const options = props();
  await act(async () => root.render(<Composer {...options} />));
  await pointer("pointerdown");
  await act(async () => vi.advanceTimersByTime(800));
  await pointer("pointercancel");
  const [session] = sessions;
  expect(session.stopped).toBe(true);
  vi.useRealTimers();
  await act(async () => session.handlers.onDone("Nur Text."));
  expect(box().value).toBe("Nur Text.");
  expect(options.onSend).not.toHaveBeenCalled();
});

it("a tap on the microphone does not take the focus from the box", async () => {
  await act(async () => root.render(<Composer {...props()} />));
  const down = new Event("pointerdown", { bubbles: true, cancelable: true });
  mic().dispatchEvent(down);
  expect(down.defaultPrevented).toBe(true);
});

it("says why dictation is unavailable instead of starting it", async () => {
  unavailable = "Dictation needs HTTPS or localhost";
  const options = props();
  await act(async () => root.render(<Composer {...options} />));
  // Not disabled: a phone has no tooltip, so a tap says why.
  expect(mic().disabled).toBe(false);
  expect(mic().title).toBe("Dictation needs HTTPS or localhost");
  await act(async () => mic().click());
  expect(options.onError).toHaveBeenCalledWith("Dictation needs HTTPS or localhost");
  expect(sessions).toHaveLength(0);
});

it("reports a failed dictation and leaves the box editable", async () => {
  const options = props();
  await act(async () => root.render(<Composer {...options} />));
  await act(async () => mic().click());
  await act(async () => sessions[0].handlers.onError("Microphone access was refused"));
  expect(options.onError).toHaveBeenCalledWith("Dictation: Microphone access was refused");
  expect(box().readOnly).toBe(false);
});

it("while a turn runs, dictating keeps the button Send, and its Escape ends the dictation, not the turn", async () => {
  const options = { ...props(), busy: true };
  await act(async () => root.render(<Composer {...options} />));
  const send = () => container.querySelector<HTMLButtonElement>(".send-button")!;
  expect(send().getAttribute("aria-label")).toBe("Stop response");
  await act(async () => mic().click());
  const [session] = sessions;
  expect(send().type).toBe("submit");
  expect(send().getAttribute("aria-label")).toBe("Add to the running turn");
  await act(async () => box().dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })));
  expect(session.stopped).toBe(true);
  expect(options.onStop).not.toHaveBeenCalled();
});
