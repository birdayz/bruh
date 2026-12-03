// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { Code, ConnectError } from "@connectrpc/connect";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import {
  BrowserControl,
  BrowserControlAction,
  BrowserHistory,
  BrowserKey_Type,
  BrowserPointer_Type,
  BrowserStatusSchema,
  type BrowserStatus,
} from "@/gen/bruh/web/v1/web_pb";
import { FRAME_QUALITIES } from "@/lib/browser";

// The JSON client and the binary one are different objects, as in rpc.ts:
// input must only ever go through the binary one.
const rpc = vi.hoisted(() => ({
  openBrowser: vi.fn(async (_request: unknown) => ({})),
  controlBrowser: vi.fn(async (_request: unknown) => ({})),
  browserInput: vi.fn(async (_request: unknown) => ({})),
  startBrowserStream: vi.fn(async (_request: unknown) => ({ streamId: "s1", offerSdp: "offer" })),
  answerBrowserStream: vi.fn(async (_request: unknown) => ({})),
  switchBrowserStream: vi.fn(async (_request: unknown) => ({})),
  stopBrowserStream: vi.fn(async (_request: unknown) => ({})),
}));
const binary = vi.hoisted(() => ({
  browserInput: vi.fn(async (_request: unknown) => ({})),
}));
vi.mock("@/lib/rpc", async (original) => ({
  ...(await original<typeof import("@/lib/rpc")>()),
  client: rpc,
  binaryClient: binary,
}));
import BrowserPane from "./browser-pane";

let root: Root;
let container: HTMLDivElement;
let frames: ReturnType<typeof vi.fn<typeof globalThis.fetch>>;
const SENTINEL = "\u200b";

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  frames = vi.fn<typeof globalThis.fetch>(async () => new Response(null, { status: 204 }));
  vi.stubGlobal("fetch", frames);
  for (const fn of [...Object.values(rpc), ...Object.values(binary)]) fn.mockClear();
  // Everything fills one 640x800 box at the origin: the pane at its size.
  vi.spyOn(Element.prototype, "getBoundingClientRect").mockReturnValue({
    left: 0, top: 0, width: 640, height: 800, right: 640, bottom: 800, x: 0, y: 0, toJSON() {},
  });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  delete (HTMLVideoElement.prototype as { requestVideoFrameCallback?: unknown }).requestVideoFrameCallback;
});

const browser = (init: Omit<MessageInitShape<typeof BrowserStatusSchema>, "$typeName"> = {}) =>
  create(BrowserStatusSchema, {
    agent: "root",
    running: true,
    viewportWidth: 1280,
    viewportHeight: 800,
    tabs: [
      { id: "t1", url: "https://example.com/", title: "Example" },
      { id: "t2", url: "https://shop.example/cart", title: "" },
    ],
    activeTab: "t1",
    control: BrowserControl.AGENT,
    ...init,
  });

/**
 * The pane as App shows it: for the viewed agent, by default the first
 * browser's, with that agent's browser if it has one.
 */
async function render(browsers: BrowserStatus[], props: Partial<Parameters<typeof BrowserPane>[0]> = {}) {
  const agent = props.agent ?? browsers[0]?.agent ?? "root";
  await act(async () =>
    root.render(
      <BrowserPane
        conversationId="c1"
        agent={agent}
        browser={browsers.find((b) => b.agent === agent)}
        mobile={false}
        width={560}
        maxWidth={900}
        onWidth={() => {}}
        onClose={() => {}}
        {...props}
      />,
    ),
  );
}
const button = (name: string) =>
  [...container.querySelectorAll("button")].find((b) => b.textContent?.trim() === name || b.getAttribute("aria-label") === name)!;
const settle = () => act(async () => new Promise((resolve) => setTimeout(resolve, 0)));
/** Waits, rendering, until `check` holds. */
async function until(check: () => boolean, what = "condition") {
  const end = Date.now() + 2000;
  while (!check()) {
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await act(async () => new Promise((resolve) => setTimeout(resolve, 5)));
  }
}
type PointerInit = { x: number; y: number; button?: number; buttons?: number; pointerType?: string; pointerId?: number };
function pointer(target: Element, type: string, init: PointerInit) {
  const event = new MouseEvent(type, { bubbles: true, cancelable: true, clientX: init.x, clientY: init.y, button: init.button ?? 0, buttons: init.buttons ?? 0 });
  Object.assign(event, { pointerType: init.pointerType ?? "mouse", pointerId: init.pointerId ?? 1 });
  target.dispatchEvent(event);
  return event;
}
const touch = (target: Element, type: string, x: number, y: number, pointerId = 1) =>
  pointer(target, type, { x, y, pointerType: "touch", pointerId });
const requests = () => binary.browserInput.mock.calls.map(([request]) => request as { tab: string; events: { kind: { case: string; value: unknown } }[] });
const sent = () => requests().flatMap((r) => r.events.map((e) => e.kind));
const surface = () => container.querySelector(".browser-input")!;
const field = () => container.querySelector<HTMLTextAreaElement>(".browser-keys")!;
const chip = () => container.querySelector(".browser-chip")!;
const key = (target: Element, type: "keydown" | "keyup", k: string, init: KeyboardEventInit = {}) => {
  const event = new KeyboardEvent(type, { key: k, code: k.length === 1 ? `Key${k.toUpperCase()}` : k, bubbles: true, cancelable: true, ...init });
  target.dispatchEvent(event);
  return event;
};
const keyDown = (k: string) => ({ case: "key", value: { type: BrowserKey_Type.DOWN, key: k } });
const keyUp = (k: string) => ({ case: "key", value: { type: BrowserKey_Type.UP, key: k } });
const press = (k: string) => [keyDown(k), keyUp(k)];
const ptr = (type: BrowserPointer_Type, x: number, y: number, button = 0) => ({ case: "pointer", value: { type, x, y, button } });
const text = (value: string) => ({ case: "text", value });
/** Types into the hidden field as a soft keyboard or an IME does. */
function edit(value: string) {
  field().value = value;
  field().dispatchEvent(new Event("input", { bubbles: true }));
}
function deferred<T = unknown>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}
const coarse = () =>
  vi.stubGlobal("matchMedia", (query: string) => ({ matches: query === "(pointer: coarse)", addEventListener() {}, removeEventListener() {} }));
const frameUrl = (i: number) => new URL(String(frames.mock.calls.at(i)![0]), "http://host");

/** Frames as the endpoint sends them: a JPEG of `width`x`height` and its tag. */
function serveFrames(width: number, height: number, bytes = 4) {
  let n = 0;
  frames.mockImplementation(async () =>
    // Bytes, not a Blob: Node's Response does not know jsdom's Blob.
    new Response(new Uint8Array(bytes), {
      status: 200,
      headers: { "content-type": "image/jpeg", etag: `"f${++n}"`, "x-bruh-frame-width": String(width), "x-bruh-frame-height": String(height) },
    }),
  );
  vi.stubGlobal("createImageBitmap", vi.fn(async () => ({ width, height, close: vi.fn() })));
  const drawImage = vi.fn();
  vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue({ drawImage } as never);
  return drawImage;
}

class FakePeer {
  static all: FakePeer[] = [];
  iceGatheringState: RTCIceGatheringState = "new";
  connectionState: RTCPeerConnectionState = "new";
  localDescription: { sdp: string } | null = null;
  closed = false;
  config: unknown;
  listeners = new Map<string, ((event?: unknown) => void)[]>();
  constructor(config: unknown) {
    this.config = config;
    FakePeer.all.push(this);
  }
  async setRemoteDescription() {}
  async createAnswer() {
    return { type: "answer" as const, sdp: "answer" };
  }
  async setLocalDescription(description: RTCSessionDescriptionInit) {
    this.localDescription = { sdp: `${description.sdp}+candidates` };
    this.iceGatheringState = "complete";
  }
  addEventListener(type: string, listener: (event?: unknown) => void) {
    this.listeners.set(type, [...(this.listeners.get(type) ?? []), listener]);
  }
  removeEventListener(type: string, listener: (event?: unknown) => void) {
    this.listeners.set(type, (this.listeners.get(type) ?? []).filter((l) => l !== listener));
  }
  emit(type: string, event?: unknown) {
    for (const listener of this.listeners.get(type) ?? []) listener(event);
  }
  connection(state: RTCPeerConnectionState) {
    this.connectionState = state;
    this.emit("connectionstatechange");
  }
  close() {
    this.closed = true;
  }
}
/** WebRTC as a browser has it, with video frames shown when the test says. */
function webrtc() {
  FakePeer.all = [];
  vi.stubGlobal("RTCPeerConnection", FakePeer);
  vi.spyOn(HTMLMediaElement.prototype, "play").mockResolvedValue(undefined);
  const rendered: (() => void)[] = [];
  Object.defineProperty(HTMLVideoElement.prototype, "requestVideoFrameCallback", {
    configurable: true,
    value: (callback: () => void) => rendered.push(callback),
  });
  return rendered;
}

it("offers to open a browser the agent has not started, and lets it be tried again", async () => {
  await render([browser({ running: false, tabs: [], activeTab: "" })]);
  expect(container.textContent).toContain("The browser isn't running");
  expect(chip().textContent).toBe("Not running");
  // The plain chip: no tone to style.
  expect([...chip().classList]).toEqual(["browser-chip"]);
  // Not running, it is neither headless nor in a window.
  expect(container.querySelector(".browser-mode")).toBeNull();
  rpc.openBrowser.mockRejectedValueOnce(new ConnectError("Firefox is not installed", Code.FailedPrecondition));
  await act(async () => button("Open browser").click());
  expect(rpc.openBrowser).toHaveBeenCalledWith({ conversationId: "c1", agent: "root" });
  await settle();
  expect(container.querySelector(".browser-toast")?.textContent).toBe("Firefox is not installed");
  expect(button("Open browser").disabled).toBe(false);
  rpc.openBrowser.mockImplementationOnce(() => new Promise(() => {}));
  await act(async () => button("Open browser").click());
  expect(button("Opening…").disabled).toBe(true);
  expect(frames).not.toHaveBeenCalled();
});

it("watches the agent's tab while it drives and offers control instead of sending input", async () => {
  await render([browser()]);
  await settle();
  expect(frameUrl(0).pathname).toBe("/api/browser/frame");
  expect(Object.fromEntries(frameUrl(0).searchParams)).toMatchObject({ conversation: "c1", agent: "root", tab: "t1", since: "" });
  expect(container.querySelector<HTMLInputElement>(".browser-url input")!.value).toBe("https://example.com/");
  expect(container.querySelector<HTMLInputElement>(".browser-url input")!.readOnly).toBe(true);
  expect(button("Back").disabled).toBe(true);
  const mode = () => container.querySelector<HTMLElement>(".browser-mode")!;
  expect([mode().textContent, mode().title]).toEqual(["Window", "Firefox runs in a window on the host"]);
  await render([browser({ headless: true })]);
  expect([mode().textContent, mode().title]).toEqual(["Headless", "Firefox runs headless: no window on the host"]);
  expect([...container.querySelectorAll("[role=tab]")].map((t) => t.textContent)).toEqual(["Example", "shop.example"]);

  await act(async () => pointer(surface(), "pointerdown", { x: 10, y: 10 }));
  expect(container.querySelector(".browser-hint")?.textContent).toContain("The agent is driving this browser.");
  // Wheel and touch while the agent drives send nothing either.
  const wheel = new WheelEvent("wheel", { deltaY: 100, clientX: 10, clientY: 300, bubbles: true, cancelable: true });
  surface().dispatchEvent(wheel);
  expect(wheel.defaultPrevented).toBe(false);
  await settle();
  expect(binary.browserInput).not.toHaveBeenCalled();

  // Another tab can be watched; frames follow it.
  await act(async () => container.querySelectorAll<HTMLButtonElement>("[role=tab]")[1].click());
  await settle();
  expect(frameUrl(-1).searchParams.get("tab")).toBe("t2");
  expect(binary.browserInput).not.toHaveBeenCalled();

  await act(async () => button("Take control").click());
  expect(rpc.controlBrowser).toHaveBeenCalledWith({ conversationId: "c1", agent: "root", action: BrowserControlAction.TAKE, note: "", tab: "t2" });
});

it("shows JPEG frames as they come, says so, and maps input to the frame", async () => {
  const drawImage = serveFrames(2560, 800);
  await render([browser({ control: BrowserControl.HUMAN })]);
  await until(() => chip().textContent === "Live · frames", "frames");
  const canvas = container.querySelector("canvas")!;
  expect([canvas.width, canvas.height]).toEqual([2560, 800]);
  expect(drawImage).toHaveBeenCalled();
  expect(canvas.hidden).toBe(false);
  expect(container.querySelector(".browser-loading")).toBeNull();
  // Each request passes back the last drawn frame's tag.
  await until(() => frames.mock.calls.length >= 3, "more frames");
  expect(frameUrl(1).searchParams.get("since")).toBe('"f1"');
  // At the pacer's quality, the best to begin with.
  expect(frameUrl(0).searchParams.get("quality")).toBe(String(FRAME_QUALITIES[0]));

  // A 3.2:1 frame in the 640x800 box is 640x200 at y=300, not the viewport's 640x400 at 200.
  pointer(surface(), "pointerdown", { x: 320, y: 350, buttons: 1 });
  pointer(surface(), "pointerup", { x: 320, y: 350 });
  await until(() => sent().length === 3, "input");
  expect(sent()).toEqual([
    ptr(BrowserPointer_Type.MOVE, 640, 200),
    ptr(BrowserPointer_Type.DOWN, 640, 200),
    ptr(BrowserPointer_Type.UP, 640, 200),
  ]);
  expect(rpc.browserInput).not.toHaveBeenCalled();
});

it("shows why frames cannot be had, and that a stopped browser is not an error", async () => {
  frames.mockImplementation(async () => new Response("capturing the tab timed out", { status: 502 }));
  await render([browser()]);
  await until(() => chip().textContent === "Can't connect", "error");
  expect(chip().getAttribute("title")).toBe("capturing the tab timed out");
  expect(container.querySelector(".browser-loading")?.textContent).toBe("capturing the tab timed out");

  // Frames again: still showing the last one when a capture fails is reconnecting.
  serveFrames(1280, 800);
  await until(() => chip().textContent === "Live · frames", "frames");
  frames.mockImplementation(async () => new Response("capturing the tab timed out", { status: 502 }));
  await until(() => chip().textContent === "Reconnecting", "reconnecting");

  // 409 is Firefox not running yet: no error to show.
  await render([]);
  frames.mockImplementation(async () => new Response("", { status: 409 }));
  await render([browser({ agent: "other" })]);
  await until(() => frames.mock.calls.some(([url]) => String(url).includes("agent=other")), "a request");
  await settle();
  expect(chip().textContent).toBe("Connecting");
});

it("does not count a frame it could not draw", async () => {
  serveFrames(1280, 800);
  // A canvas without a 2D context draws nothing.
  vi.mocked(HTMLCanvasElement.prototype.getContext).mockReturnValue(null);
  await render([browser()]);
  await until(() => frames.mock.calls.length >= 3, "frames");
  expect(chip().textContent).toBe("Connecting");
  expect(container.querySelector(".browser-loading")?.textContent).toBe("Connecting to the browser…");
  // Each request asks for a whole frame again.
  expect(frames.mock.calls.map((_, i) => frameUrl(i).searchParams.get("since"))).toEqual(frames.mock.calls.map(() => ""));
});

it("starts a restarted browser on a blank slate rather than the last run's frame", async () => {
  serveFrames(1280, 800);
  await render([browser()]);
  await until(() => chip().textContent === "Live · frames", "frames");
  await render([browser({ running: false, tabs: [], activeTab: "" })]);
  const before = frames.mock.calls.length;
  frames.mockImplementation(() => new Promise(() => {}));
  await render([browser()]);
  await until(() => frames.mock.calls.length > before, "a request");
  // Nothing drawn in this run yet, and the page may look the same as before.
  expect(chip().textContent).toBe("Connecting");
  expect(frameUrl(-1).searchParams.get("since")).toBe("");
});

it("goes live on WebRTC once video renders, stops frames, maps input to the video and falls back when it fails", async () => {
  const rendered = webrtc();
  serveFrames(1280, 800);
  await render([browser({ control: BrowserControl.HUMAN, webrtc: true })]);
  await until(() => rpc.answerBrowserStream.mock.calls.length > 0, "the answer");
  expect(rpc.startBrowserStream).toHaveBeenCalledWith({ conversationId: "c1", agent: "root", tab: "t1" });
  expect(FakePeer.all[0].config).toEqual({ iceServers: [] });
  expect(rpc.answerBrowserStream).toHaveBeenCalledWith({ conversationId: "c1", agent: "root", streamId: "s1", answerSdp: "answer+candidates" });
  // Frames meanwhile.
  await until(() => chip().textContent === "Live · frames", "frames");

  const video = container.querySelector("video")!;
  const media = { id: "stream" } as unknown as MediaStream;
  await act(async () => FakePeer.all[0].emit("track", { streams: [media], track: {} }));
  expect(video.srcObject).toBe(media);
  expect(HTMLMediaElement.prototype.play).toHaveBeenCalled();
  // Connected is not live: a frame on screen is.
  expect(chip().textContent).toBe("Live · frames");
  Object.defineProperty(video, "videoWidth", { configurable: true, value: 1280 });
  Object.defineProperty(video, "videoHeight", { configurable: true, value: 400 });
  await act(async () => rendered[0]());
  expect(chip().textContent).toBe("Live");
  expect(container.querySelector("canvas")!.hidden).toBe(true);
  await settle();
  const fetched = frames.mock.calls.length;
  await act(async () => new Promise((resolve) => setTimeout(resolve, 150)));
  expect(frames.mock.calls.length).toBe(fetched);

  // Mapped to the 3.2:1 video, not the 1.6:1 viewport.
  pointer(surface(), "pointerdown", { x: 320, y: 350, buttons: 1 });
  await until(() => sent().length === 2, "input");
  expect(sent()[1]).toEqual(ptr(BrowserPointer_Type.DOWN, 640, 200));
  pointer(surface(), "pointerup", { x: 320, y: 350 });

  // Showing another tab switches the stream, not a new one.
  await act(async () => container.querySelectorAll<HTMLButtonElement>("[role=tab]")[1].click());
  await settle();
  expect(rpc.switchBrowserStream).toHaveBeenCalledWith({ conversationId: "c1", agent: "root", streamId: "s1", tab: "t2" });
  expect(rpc.startBrowserStream).toHaveBeenCalledOnce();

  await act(async () => FakePeer.all[0].connection("failed"));
  expect(FakePeer.all[0].closed).toBe(true);
  expect(rpc.stopBrowserStream).toHaveBeenCalledWith({ conversationId: "c1", agent: "root", streamId: "s1" });
  expect(container.querySelector("canvas")!.hidden).toBe(false);
  await until(() => frames.mock.calls.length > fetched, "frames again");
  expect(chip().textContent).toBe("Live · frames");
  expect(chip().getAttribute("title")).toBe("Live video failed: The live video connection failed. Showing frames.");
  const retry = button("Try live video again");
  expect(retry.title).toBe("Try live video again (The live video connection failed.)");
  await act(async () => retry.click());
  await until(() => rpc.startBrowserStream.mock.calls.length === 2, "a new stream");
  expect(rpc.startBrowserStream).toHaveBeenLastCalledWith({ conversationId: "c1", agent: "root", tab: "t2" });

  // Closing the pane ends the stream.
  await until(() => rpc.answerBrowserStream.mock.calls.length === 2, "the second answer");
  await act(async () => root.render(<></>));
  expect(rpc.stopBrowserStream).toHaveBeenCalledTimes(2);
});

it("goes live where the video element lacks requestVideoFrameCallback once it has a picture", async () => {
  webrtc();
  delete (HTMLVideoElement.prototype as { requestVideoFrameCallback?: unknown }).requestVideoFrameCallback;
  await render([browser({ webrtc: true })]);
  await until(() => rpc.answerBrowserStream.mock.calls.length > 0, "the answer");
  const video = container.querySelector("video")!;
  const width = (value: number) => Object.defineProperty(video, "videoWidth", { configurable: true, value });
  await act(async () => FakePeer.all[0].emit("track", { streams: [{ id: "first" }], track: {} }));
  // Playing, but no picture yet.
  width(0);
  await act(async () => video.dispatchEvent(new Event("playing")));
  expect(chip().textContent).not.toBe("Live");

  // That stream fails before it shows anything, and another is set up.
  await act(async () => FakePeer.all[0].connection("failed"));
  await act(async () => button("Try live video again").click());
  await until(() => rpc.answerBrowserStream.mock.calls.length === 2, "the second answer");
  // The first stream's listener hears the element resize: not its picture.
  width(1280);
  await act(async () => video.dispatchEvent(new Event("resize")));
  expect(chip().textContent).not.toBe("Live");

  await act(async () => FakePeer.all[1].emit("track", { streams: [{ id: "second" }], track: {} }));
  await act(async () => video.dispatchEvent(new Event("resize")));
  expect(chip().textContent).toBe("Live");
});

it("sends typing, keys, clicks and navigation in order while the human drives, only in binary", async () => {
  await render([browser({ control: BrowserControl.HUMAN })]);
  expect(container.textContent).toContain("You're in control");

  // No frame yet: the viewport's shape, 640x400 at y=200.
  pointer(surface(), "pointerdown", { x: 320, y: 400, buttons: 1 });
  pointer(surface(), "pointerup", { x: 320, y: 400 });
  expect(document.activeElement).toBe(field());
  key(field(), "keydown", "h");
  key(field(), "keydown", "i");
  const enter = key(field(), "keydown", "Enter");
  expect(enter.defaultPrevented).toBe(true);
  key(field(), "keyup", "Enter");
  await settle();
  await settle();
  expect(requests().every((r) => r.tab === "t1")).toBe(true);
  expect(sent()).toEqual([
    ptr(BrowserPointer_Type.MOVE, 640, 400),
    ptr(BrowserPointer_Type.DOWN, 640, 400),
    ptr(BrowserPointer_Type.UP, 640, 400),
    text("hi"),
    keyDown("Enter"),
    keyUp("Enter"),
  ]);
  expect(rpc.browserInput).not.toHaveBeenCalled();

  binary.browserInput.mockClear();
  await act(async () => button("Reload").click());
  const address = container.querySelector<HTMLInputElement>(".browser-url input")!;
  await act(async () => address.focus());
  const setValue = (value: string) =>
    act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(address, value);
      address.dispatchEvent(new Event("input", { bubbles: true }));
    });
  await setValue("news.example");
  await act(async () => address.form!.requestSubmit());
  // An address the server would refuse, with the input sent alongside it.
  await act(async () => address.focus());
  await setValue(`https://example.com/${"x".repeat(9000)}`);
  await act(async () => address.form!.requestSubmit());
  await settle();
  await settle();
  expect(sent()).toEqual([
    { case: "history", value: BrowserHistory.RELOAD },
    { case: "navigate", value: "news.example" },
  ]);
  expect(container.querySelector(".browser-toast")?.textContent).toBe("That address is too long.");
});

it("types an IME's composition once it is done, and pastes the clipboard", async () => {
  await render([browser({ control: BrowserControl.HUMAN })]);
  expect(field().value).toBe(SENTINEL);
  field().dispatchEvent(new Event("compositionstart"));
  // A key while composing belongs to the IME.
  expect(key(field(), "keydown", "n", { isComposing: true }).defaultPrevented).toBe(false);
  edit(`${SENTINEL}nihon`);
  edit(`${SENTINEL}にほん`);
  await settle();
  expect(binary.browserInput).not.toHaveBeenCalled();
  field().value = `${SENTINEL}日本`;
  field().dispatchEvent(new Event("compositionend"));
  expect(field().value).toBe(SENTINEL);
  // Firefox's input after compositionend finds nothing new.
  edit(SENTINEL);
  await settle();

  const paste = new Event("paste", { bubbles: true, cancelable: true });
  Object.defineProperty(paste, "clipboardData", { value: { getData: (type: string) => (type === "text/plain" ? "line one\nline two" : "") } });
  field().dispatchEvent(paste);
  expect(paste.defaultPrevented).toBe(true);
  await settle();
  await settle();
  expect(sent()).toEqual([text("日本"), text("line one\nline two")]);
});

it("reads a soft keyboard's typing from the field: words in progress, corrections and Backspace", async () => {
  coarse();
  await render([browser({ control: BrowserControl.HUMAN })]);
  // A key the soft keyboard reports is typed by the field, not twice.
  const a = key(field(), "keydown", "a");
  expect(a.defaultPrevented).toBe(false);
  edit(`${SENTINEL}a`);
  expect(field().value).toBe(SENTINEL);
  // Backspace on an empty field deletes the sentinel.
  edit("");
  expect(field().value).toBe(SENTINEL);
  // A word composed and corrected while composing.
  field().dispatchEvent(new Event("compositionstart"));
  edit(`${SENTINEL}te`);
  edit(`${SENTINEL}teh`);
  edit(`${SENTINEL}the`);
  field().value = `${SENTINEL}the `;
  field().dispatchEvent(new Event("compositionend"));
  expect(field().value).toBe(SENTINEL);
  await settle();
  await settle();
  expect(sent()).toEqual([
    text("a"),
    ...press("Backspace"),
    text("teh"),
    ...press("Backspace"),
    ...press("Backspace"),
    text("he "),
  ]);
});

it("scrolls, hovers at most once a frame, and lets go of every button it pressed", async () => {
  const frameCallbacks: FrameRequestCallback[] = [];
  vi.stubGlobal("requestAnimationFrame", (callback: FrameRequestCallback) => frameCallbacks.push(callback));
  vi.stubGlobal("cancelAnimationFrame", () => {});
  await render([browser({ control: BrowserControl.HUMAN })]);
  const wheel = new WheelEvent("wheel", { deltaY: 3, deltaMode: 1, clientX: 320, clientY: 400, bubbles: true, cancelable: true });
  surface().dispatchEvent(wheel);
  expect(wheel.defaultPrevented).toBe(true);
  // A trackpad pinch zooms nothing remotely.
  const pinch = new WheelEvent("wheel", { deltaY: 5, ctrlKey: true, clientX: 320, clientY: 400, bubbles: true, cancelable: true });
  surface().dispatchEvent(pinch);
  expect(pinch.defaultPrevented).toBe(true);
  await settle();
  expect(sent()).toEqual([{ case: "wheel", value: { x: 640, y: 400, deltaX: 0, deltaY: 120 } }]);

  binary.browserInput.mockClear();
  pointer(surface(), "pointermove", { x: 100, y: 300, button: -1 });
  pointer(surface(), "pointermove", { x: 160, y: 300, button: -1 });
  expect(frameCallbacks).toHaveLength(1);
  frameCallbacks[0](0);
  await settle();
  expect(sent()).toEqual([ptr(BrowserPointer_Type.MOVE, 320, 200)]);

  binary.browserInput.mockClear();
  pointer(surface(), "pointerdown", { x: 320, y: 400, button: 0, buttons: 1 });
  // A right press while the left is held, then its release, then a cancel.
  pointer(surface(), "pointermove", { x: 320, y: 400, button: 2, buttons: 3 });
  pointer(surface(), "pointermove", { x: 320, y: 400, button: 2, buttons: 1 });
  pointer(surface(), "pointercancel", { x: 320, y: 400, button: -1 });
  await settle();
  await settle();
  expect(sent()).toEqual([
    ptr(BrowserPointer_Type.MOVE, 640, 400),
    ptr(BrowserPointer_Type.DOWN, 640, 400),
    ptr(BrowserPointer_Type.DOWN, 640, 400, 2),
    ptr(BrowserPointer_Type.UP, 640, 400, 2),
    ptr(BrowserPointer_Type.UP, 640, 400),
  ]);
  // A press in the letterbox misses the page.
  binary.browserInput.mockClear();
  pointer(surface(), "pointerdown", { x: 320, y: 50, buttons: 1 });
  await settle();
  expect(binary.browserInput).not.toHaveBeenCalled();
});

it("taps to click, drags to scroll and long-presses to right-click", async () => {
  await render([browser({ control: BrowserControl.HUMAN })]);
  const touchStart = new Event("touchstart", { bubbles: true, cancelable: true });
  surface().dispatchEvent(touchStart);
  // No emulated mouse, focus change or click from the finger.
  expect(touchStart.defaultPrevented).toBe(true);

  touch(surface(), "pointerdown", 320, 400);
  touch(surface(), "pointerup", 320, 400);
  await settle();
  expect(sent()).toEqual([ptr(BrowserPointer_Type.MOVE, 640, 400), ptr(BrowserPointer_Type.DOWN, 640, 400), ptr(BrowserPointer_Type.UP, 640, 400)]);

  // Dragging up 50 px scrolls the page down 100 page px, at where it began.
  binary.browserInput.mockClear();
  touch(surface(), "pointerdown", 320, 400, 2);
  touch(surface(), "pointermove", 320, 350, 2);
  await settle();
  touch(surface(), "pointermove", 330, 340, 2);
  touch(surface(), "pointerup", 330, 340, 2);
  await settle();
  await settle();
  expect(sent()).toEqual([
    { case: "wheel", value: { x: 640, y: 400, deltaX: -0, deltaY: 100 } },
    { case: "wheel", value: { x: 640, y: 400, deltaX: -20, deltaY: 20 } },
  ]);

  binary.browserInput.mockClear();
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  touch(surface(), "pointerdown", 320, 400, 3);
  await act(async () => vi.advanceTimersByTime(549));
  expect(binary.browserInput).not.toHaveBeenCalled();
  await act(async () => vi.advanceTimersByTime(1));
  touch(surface(), "pointerup", 320, 400, 3);
  await act(async () => vi.advanceTimersByTimeAsync(0));
  expect(sent()).toEqual([ptr(BrowserPointer_Type.MOVE, 640, 400), ptr(BrowserPointer_Type.DOWN, 640, 400, 2), ptr(BrowserPointer_Type.UP, 640, 400, 2)]);
});

it("pinches to zoom the picture, pans it, and double-taps back, sending nothing", async () => {
  await render([browser()]);
  const stage = container.querySelector<HTMLElement>(".browser-stage")!;
  touch(surface(), "pointerdown", 100, 100, 1);
  touch(surface(), "pointerdown", 200, 100, 2);
  await act(async () => touch(surface(), "pointermove", 300, 100, 2));
  // Twice the distance; the content under the fingers stays under them.
  expect(stage.style.transform).toBe("translate(-100px, -100px) scale(2)");
  expect(button("Reset zoom")).toBeDefined();
  touch(surface(), "pointerup", 300, 100, 2);
  // The finger left down does nothing until it lifts.
  await act(async () => touch(surface(), "pointermove", 50, 50, 1));
  expect(stage.style.transform).toBe("translate(-100px, -100px) scale(2)");
  touch(surface(), "pointerup", 50, 50, 1);

  // Zoomed, one finger pans while the agent drives.
  touch(surface(), "pointerdown", 300, 300, 3);
  await act(async () => touch(surface(), "pointermove", 340, 280, 3));
  expect(stage.style.transform).toBe("translate(-60px, -120px) scale(2)");
  touch(surface(), "pointerup", 340, 280, 3);

  // One tap while zoomed keeps the zoom, and tells the watcher who drives.
  await act(async () => {
    touch(surface(), "pointerdown", 300, 300, 4);
    touch(surface(), "pointerup", 300, 300, 4);
  });
  expect(stage.style.transform).toBe("translate(-60px, -120px) scale(2)");
  expect(container.querySelector(".browser-hint")).not.toBeNull();
  // A second one soon after is the double-tap.
  await act(async () => {
    touch(surface(), "pointerdown", 300, 300, 5);
    touch(surface(), "pointerup", 300, 300, 5);
  });
  expect(stage.style.transform).toBe("");
  expect(button("Reset zoom")).toBeUndefined();
  await settle();
  expect(binary.browserInput).not.toHaveBeenCalled();
});

it("pinches while the human drives without the first finger clicking, scrolling or right-clicking", async () => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  await render([browser({ control: BrowserControl.HUMAN })]);
  const stage = container.querySelector<HTMLElement>(".browser-stage")!;
  touch(surface(), "pointerdown", 100, 100, 1);
  touch(surface(), "pointerdown", 200, 100, 2);
  await act(async () => touch(surface(), "pointermove", 300, 100, 2));
  expect(stage.style.transform).toBe("translate(-100px, -100px) scale(2)");
  // Long past a long press.
  await act(async () => vi.advanceTimersByTimeAsync(1000));
  touch(surface(), "pointerup", 300, 100, 2);
  // The finger left behind moves far: no scroll either.
  await act(async () => touch(surface(), "pointermove", 100, 400, 1));
  touch(surface(), "pointerup", 100, 400, 1);
  await act(async () => vi.advanceTimersByTimeAsync(0));
  expect(binary.browserInput).not.toHaveBeenCalled();
  expect(stage.style.transform).toBe("translate(-100px, -100px) scale(2)");
});

it("double-taps back to unzoomed while the human drives: the first tap clicks, the second does not", async () => {
  await render([browser({ control: BrowserControl.HUMAN })]);
  const stage = container.querySelector<HTMLElement>(".browser-stage")!;
  touch(surface(), "pointerdown", 100, 100, 1);
  touch(surface(), "pointerdown", 200, 100, 2);
  await act(async () => touch(surface(), "pointermove", 300, 100, 2));
  touch(surface(), "pointerup", 300, 100, 2);
  touch(surface(), "pointerup", 300, 100, 1);
  expect(stage.style.transform).toBe("translate(-100px, -100px) scale(2)");
  await settle();
  expect(binary.browserInput).not.toHaveBeenCalled();

  const click = [ptr(BrowserPointer_Type.MOVE, 640, 400), ptr(BrowserPointer_Type.DOWN, 640, 400), ptr(BrowserPointer_Type.UP, 640, 400)];
  // A tap while zoomed is a click, and keeps the zoom.
  await act(async () => {
    touch(surface(), "pointerdown", 320, 400, 3);
    touch(surface(), "pointerup", 320, 400, 3);
  });
  await settle();
  expect(sent()).toEqual(click);
  expect(stage.style.transform).toBe("translate(-100px, -100px) scale(2)");
  // A second one soon after unzooms, and clicks nothing.
  await act(async () => {
    touch(surface(), "pointerdown", 320, 400, 4);
    touch(surface(), "pointerup", 320, 400, 4);
  });
  await settle();
  expect(sent()).toEqual(click);
  expect(stage.style.transform).toBe("");
  // Unzoomed, a quick second tap is a click too: the page's double click.
  await act(async () => {
    touch(surface(), "pointerdown", 320, 400, 5);
    touch(surface(), "pointerup", 320, 400, 5);
    touch(surface(), "pointerdown", 320, 400, 6);
    touch(surface(), "pointerup", 320, 400, 6);
  });
  await settle();
  await settle();
  expect(sent()).toEqual([...click, ...click, ...click]);
});

/** A finger's tap, and what the server says it left focus in. */
async function tapInto(x: number, y: number, id: number, editable: boolean | undefined) {
  binary.browserInput.mockResolvedValueOnce(editable === undefined ? {} : { editable });
  await act(async () => {
    touch(surface(), "pointerdown", x, y, id);
    touch(surface(), "pointerup", x, y, id);
  });
  await settle();
  await settle();
}

it("brings the keyboard up for a tap into something to type into, and puts it away for a tap off it", async () => {
  await render([browser({ control: BrowserControl.HUMAN })]);
  expect(document.activeElement).not.toBe(field());
  await tapInto(320, 400, 1, true);
  expect(document.activeElement).toBe(field());
  // Where the tap was, for an IME's candidates.
  expect([field().style.left, field().style.top]).toEqual(["320px", "400px"]);
  // Another field: it stays up, and moves there.
  await tapInto(100, 300, 2, true);
  expect(document.activeElement).toBe(field());
  expect([field().style.left, field().style.top]).toEqual(["100px", "300px"]);
  // Nothing said either way changes nothing.
  await tapInto(150, 300, 3, undefined);
  expect(document.activeElement).toBe(field());
  // Off a field: down, as a phone's browser does.
  await tapInto(200, 500, 4, false);
  expect(document.activeElement).not.toBe(field());
  await tapInto(250, 500, 5, false);
  expect(document.activeElement).not.toBe(field());
  // The taps themselves went out as clicks all along.
  expect(sent().filter((e) => e.case === "pointer" && (e.value as { type: number }).type === BrowserPointer_Type.UP)).toHaveLength(5);
});

it("leaves up a keyboard the keyboard button brought, and a mouse's focus", async () => {
  await render([browser({ control: BrowserControl.HUMAN })], { mobile: true });
  await act(async () => button("Keyboard").click());
  expect(document.activeElement).toBe(field());
  await tapInto(200, 500, 1, false);
  expect(document.activeElement).toBe(field());
  // Into a field and off it again: still the button's keyboard.
  await tapInto(320, 400, 2, true);
  await tapInto(200, 500, 3, false);
  expect(document.activeElement).toBe(field());
  // A tap's keyboard, put away by the button, comes back only by a tap.
  await act(async () => button("Keyboard").click());
  expect(document.activeElement).not.toBe(field());
  await tapInto(320, 400, 4, true);
  expect(document.activeElement).toBe(field());
  await act(async () => button("Keyboard").click());
  await act(async () => button("Keyboard").click());
  await tapInto(200, 500, 5, false);
  expect(document.activeElement).toBe(field());

  // A mouse focuses the field itself, whatever its click lands on.
  await act(async () => field().blur());
  binary.browserInput.mockResolvedValueOnce({ editable: false });
  pointer(surface(), "pointerdown", { x: 320, y: 400, buttons: 1 });
  pointer(surface(), "pointerup", { x: 320, y: 400 });
  await settle();
  await settle();
  expect(document.activeElement).toBe(field());
});

it("lets go of an editable outside the pane when control is taken on a touch screen, not with a mouse", async () => {
  const outside = document.createElement("textarea");
  document.body.append(outside);
  try {
    // With a mouse, chatting while in control is fine.
    await render([browser()]);
    await act(async () => outside.focus());
    await render([browser({ control: BrowserControl.HUMAN })]);
    expect(document.activeElement).toBe(outside);

    await render([]);
    coarse();
    await act(async () => outside.focus());
    // Watching takes nothing.
    await render([browser()]);
    expect(document.activeElement).toBe(outside);
    await render([browser({ control: BrowserControl.HUMAN })]);
    // A touch screen's keyboard would have typed the page's text into it.
    expect(document.activeElement).not.toBe(outside);
    // The pane's own keyboard stays, whatever the layout does.
    await act(async () => field().focus());
    await render([browser({ control: BrowserControl.HUMAN })], { mobile: true });
    expect(document.activeElement).toBe(field());
  } finally {
    outside.remove();
  }
});

it.each([
  ["an iPhone", "iPhone", 5],
  ["an iPad that says it is a Mac", "MacIntel", 5],
])("leaves the keyboard to its button on %s, where only a gesture raises one", async (_name, platform, touchPoints) => {
  vi.spyOn(navigator, "platform", "get").mockReturnValue(platform);
  // jsdom has none of its own.
  Object.defineProperty(navigator, "maxTouchPoints", { configurable: true, get: () => touchPoints });
  try {
    await render([browser({ control: BrowserControl.HUMAN })], { mobile: true });
    await tapInto(320, 400, 1, true);
    // A focus from the reply would show nothing there.
    expect(document.activeElement).not.toBe(field());
    // So the button's first press brings the keyboard, rather than hiding none.
    await act(async () => button("Keyboard").click());
    expect(document.activeElement).toBe(field());
    await tapInto(200, 500, 2, false);
    expect(document.activeElement).toBe(field());
  } finally {
    delete (navigator as { maxTouchPoints?: number }).maxTouchPoints;
  }
});

it("raises no keyboard for a tap's reply that comes once control is back with the agent", async () => {
  const reply = deferred<object>();
  binary.browserInput.mockImplementationOnce(() => reply.promise);
  await render([browser({ control: BrowserControl.HUMAN })]);
  await act(async () => {
    touch(surface(), "pointerdown", 320, 400, 1);
    touch(surface(), "pointerup", 320, 400, 1);
  });
  await settle();
  expect(binary.browserInput).toHaveBeenCalledOnce();
  await render([browser()]);
  await act(async () => reply.resolve({ editable: true }));
  await settle();
  expect(document.activeElement).not.toBe(field());
});

it("raises no keyboard for a tap's reply that comes while control is being returned", async () => {
  const reply = deferred<object>();
  binary.browserInput.mockImplementationOnce(() => reply.promise);
  await render([browser({ control: BrowserControl.HUMAN })]);
  await act(async () => {
    touch(surface(), "pointerdown", 320, 400, 1);
    touch(surface(), "pointerup", 320, 400, 1);
  });
  await settle();
  // Return to agent waits for the tap in flight before letting go.
  await act(async () => button("Return to agent").click());
  expect(rpc.controlBrowser).not.toHaveBeenCalled();
  await act(async () => reply.resolve({ editable: true }));
  await settle();
  expect(document.activeElement).not.toBe(field());
  expect(rpc.controlBrowser).toHaveBeenCalledWith(expect.objectContaining({ action: BrowserControlAction.RELEASE }));
});

it("asks for smaller frames of an animated page as the budget runs out", async () => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "performance"] });
  // Every answer a new frame, each more than the budget pays for at 30 a second.
  serveFrames(1280, 800, 90 * 1024);
  await render([browser()]);
  for (let i = 0; i < 40; i++) await act(async () => vi.advanceTimersByTimeAsync(100));
  const asked = frames.mock.calls.map((_, i) => Number(frameUrl(i).searchParams.get("quality")));
  expect(asked[0]).toBe(FRAME_QUALITIES[0]);
  expect([...new Set(asked)]).toEqual(FRAME_QUALITIES);
});

it("opens no keyboard for a long press, which is a right click", async () => {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  await render([browser({ control: BrowserControl.HUMAN })]);
  binary.browserInput.mockResolvedValueOnce({ editable: true });
  touch(surface(), "pointerdown", 320, 400, 1);
  await act(async () => vi.advanceTimersByTimeAsync(600));
  touch(surface(), "pointerup", 320, 400, 1);
  await act(async () => vi.advanceTimersByTimeAsync(0));
  expect(sent().map((e) => (e.value as { button: number }).button)).toEqual([0, 2, 2]);
  expect(document.activeElement).not.toBe(field());
});

it("manages tabs while the human drives and shows a tab that opens", async () => {
  await render([browser({ control: BrowserControl.HUMAN })]);
  await act(async () => container.querySelectorAll<HTMLButtonElement>("[role=tab]")[1].click());
  key(field(), "keydown", "x");
  await settle();
  await settle();
  expect(requests().map((r) => [r.tab, r.events.map((e) => e.kind)])).toEqual([
    ["t1", [{ case: "selectTab", value: "t2" }]],
    // Typing goes to the tab now shown.
    ["t2", [text("x")]],
  ]);
  expect(container.querySelectorAll("[role=tab]")[1].getAttribute("aria-selected")).toBe("true");

  binary.browserInput.mockClear();
  await act(async () => button("Close tab Example").click());
  await act(async () => button("New tab").click());
  await act(async () => button("Back").click());
  await act(async () => button("Forward").click());
  await settle();
  await settle();
  expect(sent()).toEqual([
    { case: "closeTab", value: "t1" },
    { case: "newTab", value: { url: "" } },
    { case: "history", value: BrowserHistory.BACK },
    { case: "history", value: BrowserHistory.FORWARD },
  ]);

  await render([browser({
    control: BrowserControl.HUMAN,
    tabs: [{ id: "t2", url: "https://shop.example/cart", title: "" }, { id: "t3", url: "about:blank", title: "" }],
  })]);
  const tabs = [...container.querySelectorAll("[role=tab]")];
  expect(tabs.map((t) => [t.textContent, t.getAttribute("aria-selected")])).toEqual([["shop.example", "false"], ["New tab", "true"]]);
  await until(() => frameUrl(-1).searchParams.get("tab") === "t3", "frames of the new tab");
});

it("is a sheet on a phone, with keys for what a soft keyboard lacks", async () => {
  const viewport = Object.assign(new EventTarget(), { height: 500, offsetTop: 40 });
  vi.stubGlobal("visualViewport", viewport);
  await render([browser({ control: BrowserControl.HUMAN })], { mobile: true });
  const pane = container.querySelector<HTMLElement>(".browser-pane")!;
  expect(pane.classList.contains("is-sheet")).toBe(true);
  expect(pane.style.width).toBe("");
  expect(container.querySelector("[role=separator]")).toBeNull();
  expect(pane.style.getPropertyValue("--browser-sheet-height")).toBe("500px");
  expect(pane.style.getPropertyValue("--browser-sheet-top")).toBe("40px");
  // The soft keyboard comes up.
  viewport.height = 260;
  viewport.dispatchEvent(new Event("resize"));
  expect(pane.style.getPropertyValue("--browser-sheet-height")).toBe("260px");

  const keyboard = button("Keyboard");
  await act(async () => keyboard.click());
  expect(document.activeElement).toBe(field());
  // The keys keep the keyboard up.
  const esc = button("Esc");
  expect(pointer(esc, "pointerdown", { x: 0, y: 0 }).defaultPrevented).toBe(true);
  await act(async () => {
    esc.click();
    button("Tab").click();
    button("Enter").click();
    button("Backspace").click();
    button("Left").click();
    button("Up").click();
    button("Down").click();
    button("Right").click();
  });
  await settle();
  expect(sent()).toEqual(["Escape", "Tab", "Enter", "Backspace", "ArrowLeft", "ArrowUp", "ArrowDown", "ArrowRight"].flatMap(press));
  await act(async () => keyboard.click());
  expect(document.activeElement).not.toBe(field());

  // Watching, there are no keys to send.
  await render([browser()], { mobile: true });
  expect(container.querySelector(".browser-keybar")).toBeNull();
});

it("lets go of held keys before returning control", async () => {
  await render([browser({ control: BrowserControl.HUMAN })]);
  await act(async () => field().focus());
  key(field(), "keydown", "Shift", { code: "ShiftLeft" });
  await settle();
  await act(async () => button("Return to agent").click());
  await settle();
  expect(sent().at(-1)).toEqual(keyUp("Shift"));
  expect(rpc.controlBrowser).toHaveBeenLastCalledWith(expect.objectContaining({ action: BrowserControlAction.RELEASE }));
  expect(rpc.controlBrowser.mock.invocationCallOrder.at(-1)!).toBeGreaterThan(binary.browserInput.mock.invocationCallOrder.at(-1)!);
});

it("hands back through the pane when asked from outside, only for the browser shown", async () => {
  const handback = { current: null as ((agent: string) => boolean) | null };
  await render([browser({ control: BrowserControl.HUMAN })], { handback });
  await act(async () => field().focus());
  key(field(), "keydown", "Control", { code: "ControlLeft" });
  await settle();
  expect(handback.current?.("lead")).toBe(false);
  await act(async () => {
    expect(handback.current?.("root")).toBe(true);
  });
  await settle();
  expect(sent().at(-1)).toEqual(keyUp("Control"));
  expect(rpc.controlBrowser).toHaveBeenCalledOnce();
  expect(rpc.controlBrowser).toHaveBeenCalledWith({ conversationId: "c1", agent: "root", action: BrowserControlAction.RELEASE, note: "", tab: "t1" });
  await render([]);
  expect(handback.current).toBeNull();
});

it("pauses recording, marks moments with a note, and photographs nothing while private", async () => {
  await render([browser({ control: BrowserControl.HUMAN, recordedSteps: 4 })]);
  expect(container.querySelector(".browser-steps")?.textContent).toBe("4 steps recorded");
  await act(async () => button("Mark").click());
  const note = container.querySelector<HTMLInputElement>(".browser-mark input")!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(note, "total is wrong");
    note.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => note.form!.requestSubmit());
  expect(rpc.controlBrowser).toHaveBeenLastCalledWith({ conversationId: "c1", agent: "root", action: BrowserControlAction.MARK, note: "total is wrong", tab: "t1" });
  await settle();
  expect(container.querySelector(".browser-toast")?.textContent).toBe("Marked: total is wrong");

  await act(async () => button("Mark").click());
  expect(container.querySelector(".browser-mark")).not.toBeNull();
  await act(async () => button("Private").click());
  expect(rpc.controlBrowser).toHaveBeenLastCalledWith(expect.objectContaining({ action: BrowserControlAction.PRIVATE_ON }));
  await render([browser({ control: BrowserControl.HUMAN, privateMode: true })]);
  expect(button("Private").getAttribute("aria-pressed")).toBe("true");
  expect(button("Private").classList.contains("is-private")).toBe(true);
  expect(container.textContent).toContain("Private: not recording");
  // The open note goes, and Mark is off until private mode ends.
  expect(container.querySelector(".browser-mark")).toBeNull();
  expect(button("Mark").disabled).toBe(true);
  await act(async () => button("Private").click());
  expect(rpc.controlBrowser).toHaveBeenLastCalledWith(expect.objectContaining({ action: BrowserControlAction.PRIVATE_OFF }));
  // The note dropped then stays dropped once private mode ends.
  await render([browser({ control: BrowserControl.HUMAN })]);
  expect(container.querySelector(".browser-mark")).toBeNull();
  expect(button("Mark").disabled).toBe(false);
  expect(button("Mark").getAttribute("aria-expanded")).toBe("false");
  expect(button("Mark").classList.contains("is-on")).toBe(false);
});

it("marks a moment while the agent drives, without taking control", async () => {
  await render([browser()]);
  expect(container.textContent).toContain("The agent is driving");
  const mark = button("Mark");
  // Beside Take control, in the same bar.
  expect(mark.parentElement).toBe(button("Take control").parentElement);
  await act(async () => mark.click());
  expect(mark.getAttribute("aria-expanded")).toBe("true");
  const note = container.querySelector<HTMLInputElement>(".browser-mark input")!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(note, "this banner is new");
    note.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await act(async () => note.form!.requestSubmit());
  await settle();
  expect(rpc.controlBrowser.mock.calls).toEqual([
    [{ conversationId: "c1", agent: "root", action: BrowserControlAction.MARK, note: "this banner is new", tab: "t1" }],
  ]);
  expect(container.querySelector(".browser-mark")).toBeNull();
  expect(container.querySelector(".browser-toast")?.textContent).toBe("Marked: this banner is new");
  // Still watching: nothing was taken or sent.
  expect(container.textContent).toContain("The agent is driving");
  expect(binary.browserInput).not.toHaveBeenCalled();
});

it("shows control actions that fail and lets them be tried again", async () => {
  rpc.controlBrowser.mockRejectedValueOnce(new ConnectError("the agent is mid-action", Code.Aborted));
  await render([browser()]);
  await act(async () => button("Take control").click());
  await settle();
  expect(container.querySelector(".browser-toast")?.textContent).toBe("the agent is mid-action");
  expect(button("Take control").disabled).toBe(false);

  await render([browser({ control: BrowserControl.HUMAN })]);
  rpc.controlBrowser.mockRejectedValueOnce(new ConnectError("no screenshot", Code.Internal));
  await act(async () => button("Mark").click());
  await act(async () => container.querySelector<HTMLFormElement>(".browser-mark")!.requestSubmit());
  await settle();
  expect(container.querySelector(".browser-toast")?.textContent).toBe("no screenshot");
  rpc.controlBrowser.mockRejectedValueOnce(new ConnectError("still busy", Code.Aborted));
  await act(async () => button("Return to agent").click());
  await settle();
  expect(container.querySelector(".browser-toast")?.textContent).toBe("still busy");
  expect(button("Return to agent").disabled).toBe(false);
});

it("drops input queued behind a request refused for want of control", async () => {
  const first = deferred<object>();
  binary.browserInput.mockImplementationOnce(() => first.promise);
  await render([browser({ control: BrowserControl.HUMAN })]);
  key(field(), "keydown", "a");
  await settle();
  expect(binary.browserInput).toHaveBeenCalledOnce();
  key(field(), "keydown", "b");
  key(field(), "keydown", "Enter");
  await act(async () => first.reject(new ConnectError("not in control", Code.FailedPrecondition)));
  await settle();
  await settle();
  expect(binary.browserInput).toHaveBeenCalledOnce();
  expect(container.querySelector(".browser-toast")?.textContent).toBe("You no longer have control of this browser.");
});

it("shows other input failures as they are and carries on with what was queued", async () => {
  const first = deferred<object>();
  binary.browserInput.mockImplementationOnce(() => first.promise);
  await render([browser({ control: BrowserControl.HUMAN })]);
  key(field(), "keydown", "a");
  await settle();
  // Typed while the request that will fail is in flight.
  key(field(), "keydown", "b");
  await act(async () => first.reject(new ConnectError("no such tab", Code.NotFound)));
  await settle();
  await settle();
  expect(container.querySelector(".browser-toast")?.textContent).toBe("no such tab");
  expect(requests().map((r) => r.events.map((e) => e.kind))).toEqual([[text("a")], [text("b")]]);
});

it("sends nothing still queued once control is back with the agent", async () => {
  const first = deferred<object>();
  binary.browserInput.mockImplementationOnce(() => first.promise);
  await render([browser({ control: BrowserControl.HUMAN })]);
  key(field(), "keydown", "a");
  await settle();
  key(field(), "keydown", "b");
  await render([browser()]);
  await act(async () => first.resolve({}));
  await settle();
  await settle();
  expect(binary.browserInput).toHaveBeenCalledOnce();
});

it("resizes by dragging or with the arrow keys, saying when it is done", async () => {
  const onWidth = vi.fn();
  await render([browser()], { onWidth });
  const handle = container.querySelector("[role=separator]")!;
  expect(handle.getAttribute("aria-valuenow")).toBe("560");
  pointer(handle, "pointerdown", { x: 500, y: 0 });
  pointer(handle, "pointermove", { x: 450, y: 0 });
  pointer(handle, "pointermove", { x: 0, y: 0 });
  pointer(handle, "pointermove", { x: 2000, y: 0 });
  pointer(handle, "pointerup", { x: 440, y: 0 });
  // Moving the edge left widens the pane, within its bounds.
  expect(onWidth.mock.calls).toEqual([[610, false], [900, false], [320, false], [620, true]]);
  onWidth.mockClear();
  key(handle, "keydown", "ArrowLeft");
  key(handle, "keydown", "ArrowLeft", { shiftKey: true });
  key(handle, "keydown", "ArrowRight");
  expect(onWidth.mock.calls).toEqual([[592, true], [656, true], [528, true]]);
});

it("follows the viewed agent: another's browser is a fresh view, and one with none shows nothing of the last", async () => {
  webrtc();
  serveFrames(1280, 800);
  const onClose = vi.fn();
  const browsers = [browser({ webrtc: true }), browser({ agent: "lead", activeTab: "t2" })];
  await render(browsers, { agent: "root", onClose });
  await until(() => rpc.answerBrowserStream.mock.calls.length > 0, "root's stream");
  await until(() => chip().textContent === "Live · frames", "root's frames");
  // A note begun for root's browser.
  await act(async () => button("Mark").click());
  expect(container.querySelector(".browser-mark")).not.toBeNull();

  // Viewing lead: root's stream ends, lead's frames begin, nothing of root's view stays.
  await render(browsers, { agent: "lead", onClose });
  expect(container.querySelector(".browser-mark")).toBeNull();
  expect(button("Mark").getAttribute("aria-expanded")).toBe("false");
  expect(FakePeer.all[0].closed).toBe(true);
  expect(rpc.stopBrowserStream).toHaveBeenCalledWith({ conversationId: "c1", agent: "root", streamId: "s1" });
  await until(() => frames.mock.calls.some(([url]) => String(url).includes("agent=lead")), "lead's frames");
  expect(frameUrl(-1).searchParams.get("tab")).toBe("t2");
  expect(container.querySelector(".browser-view")?.getAttribute("data-agent")).toBe("lead");

  // Scout has no browser, on a phone: no media, no controls, a way out.
  await render(browsers, { agent: "scout", onClose, mobile: true });
  const fetched = frames.mock.calls.length;
  const pane = container.querySelector(".browser-pane")!;
  expect(pane.classList.contains("is-sheet")).toBe(true);
  expect(pane.textContent).toContain("No browser");
  expect(pane.querySelector("video, canvas, .browser-chip, .browser-control, [role=tab]")).toBeNull();
  expect(button("Open browser")).toBeUndefined();
  await act(async () => new Promise((resolve) => setTimeout(resolve, 150)));
  expect(frames.mock.calls.length).toBe(fetched);
  expect(rpc.startBrowserStream).toHaveBeenCalledOnce();
  await act(async () => button("Close browser").click());
  expect(onClose).toHaveBeenCalledOnce();
});

it("announces who drives", async () => {
  await render([browser()]);
  await render([browser({ control: BrowserControl.HUMAN })]);
  // Refused, not queued: nothing the agent tried runs later.
  expect(container.querySelector("[aria-live=polite]")?.textContent).toBe(
    "You're in control of the browser. The agent's browser actions are refused until you return it.",
  );
  await render([browser()]);
  expect(container.querySelector("[aria-live=polite]")?.textContent).toBe("The agent is driving the browser again.");
});
