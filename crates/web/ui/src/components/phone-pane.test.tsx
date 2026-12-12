// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import PhonePane from "./phone-pane";

class FakeSocket {
  static last: FakeSocket | null = null;
  static OPEN = 1;
  readyState = 1;
  binaryType = "";
  sent: unknown[] = [];
  onmessage: ((e: { data: unknown }) => void) | null = null;
  onclose: (() => void) | null = null;
  constructor(public url: string) {
    FakeSocket.last = this;
  }
  send(data: string) {
    this.sent.push(JSON.parse(data));
  }
  close() {}
  serve(message: object) {
    this.onmessage?.({ data: JSON.stringify(message) });
  }
}

class FakeDecoder {
  state = "unconfigured";
  configure() {
    this.state = "configured";
  }
  decode() {}
  close() {
    this.state = "closed";
  }
}

let container: HTMLDivElement;
let root: Root;
const devices = vi.fn();

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("WebSocket", FakeSocket);
  vi.stubGlobal("VideoDecoder", FakeDecoder);
  vi.stubGlobal("fetch", vi.fn(async () => ({ ok: true, json: async () => devices() })));
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
  FakeSocket.last = null;
});

const settle = () => act(async () => new Promise((r) => setTimeout(r, 0)));
const button = (name: string) =>
  [...container.querySelectorAll("button")].find((b) => b.textContent?.includes(name) || b.getAttribute("aria-label") === name)!;

describe("PhonePane", () => {
  it("shows still frames where the browser cannot decode video, and can always be closed", async () => {
    vi.stubGlobal("VideoDecoder", undefined);
    delete (window as { VideoDecoder?: unknown }).VideoDecoder;
    const bitmap = { width: 640, height: 1280, close: vi.fn() };
    vi.stubGlobal("createImageBitmap", vi.fn(async () => bitmap));
    const fetch = vi.fn(async (url: string) =>
      url.startsWith("/api/phone/devices")
        ? { ok: true, status: 200, json: async () => ({ available: true, devices: [{ serial: "711K", name: "Pixel 2 XL", state: "device", human: false }] }) }
        : { ok: true, status: 200, headers: new Headers({ "x-frame": "abc" }), blob: async () => new Blob(["x"]) },
    );
    vi.stubGlobal("fetch", fetch);
    HTMLCanvasElement.prototype.getContext = vi.fn(() => ({ drawImage: vi.fn() })) as never;
    const onClose = vi.fn();
    act(() => root.render(<PhonePane mobile={true} width={400} onClose={onClose} />));
    await settle();
    await settle();
    expect(FakeSocket.last!.url).toContain("video=0");
    expect(fetch.mock.calls.some(([u]) => String(u).startsWith("/api/phone/frame?serial=711K"))).toBe(true);
    expect(container.textContent).toContain("still frames");
    expect(container.textContent).not.toContain("cannot play");
    act(() => button("Close phone").click());
    expect(onClose).toHaveBeenCalled();
  });


  it("says how to connect a phone when none is", async () => {
    devices.mockReturnValue({ available: true, devices: [{ serial: "A", name: "Pixel 2 XL", state: "unauthorized", human: false }] });
    act(() => root.render(<PhonePane mobile={false} width={400} onClose={() => {}} />));
    await settle();
    expect(container.textContent).toContain("Pixel 2 XL is plugged in: unlock it and allow USB debugging");
    expect(FakeSocket.last).toBeNull();
  });

  it("streams the phone, and drives it only once control is taken", async () => {
    devices.mockReturnValue({ available: true, devices: [{ serial: "711K", name: "Pixel 2 XL", state: "device", human: false }] });
    act(() => root.render(<PhonePane mobile={false} width={400} onClose={() => {}} />));
    await settle();
    const ws = FakeSocket.last!;
    expect(ws.url).toContain("/api/phone/stream?serial=711K");
    act(() => ws.serve({ type: "control", holder: "agent", you: false }));
    expect(button("Back").disabled).toBe(true);

    act(() => button("Take control").click());
    expect(ws.sent).toEqual([{ type: "take" }]);
    // Control flips when the server says so, not when the button is pressed.
    expect(button("Back").disabled).toBe(true);
    act(() => ws.serve({ type: "control", holder: "human", you: true }));
    expect(container.textContent).toContain("you're in control");
    act(() => button("Back").click());
    expect(ws.sent.at(-1)).toEqual({ type: "key", key: "back" });

    const input = container.querySelector<HTMLInputElement>(".phone-type input")!;
    act(() => {
      const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
      set.call(input, "Grüße");
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    act(() => input.form!.requestSubmit());
    expect(ws.sent.at(-1)).toEqual({ type: "text", text: "Grüße" });

    act(() => button("Hand back").click());
    expect(ws.sent.at(-1)).toEqual({ type: "release" });
    act(() => ws.serve({ type: "control", holder: "human", you: false }));
    expect(button("Return to agent")).toBeDefined();
    expect(button("Back").disabled).toBe(true);
  });
});
