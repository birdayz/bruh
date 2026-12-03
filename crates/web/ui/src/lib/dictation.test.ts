// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { Dictation } from "./dictation";

afterEach(() => vi.unstubAllGlobals());

it("reopens the microphone and context when no audio arrives, and stops cleanly when stuck", async () => {
  vi.useFakeTimers();
  const contexts: { state: string; closed: boolean }[] = [];
  const ports: { onmessage: ((e: { data: unknown }) => void) | null; postMessage: () => void }[] = [];
  const sent: unknown[] = [];
  class Context {
    state = "running";
    closed = false;
    audioWorklet = { addModule: vi.fn(async () => {}) };
    destination = {};
    constructor() {
      contexts.push(this);
    }
    resume = vi.fn(async () => {});
    close = vi.fn(async () => {
      this.closed = true;
    });
    addEventListener = vi.fn();
    createMediaStreamSource = () => ({ connect: (n: unknown) => n });
    createGain = () => ({ gain: { value: 1 }, connect: (n: unknown) => n });
  }
  class Socket {
    static OPEN = 1;
    static CONNECTING = 0;
    readyState = 1;
    binaryType = "";
    onopen = null;
    onmessage = null;
    onclose = null;
    send = vi.fn((d: unknown) => sent.push(d));
    close = vi.fn();
    addEventListener = vi.fn();
  }
  vi.stubGlobal("AudioContext", Context);
  vi.stubGlobal("WebSocket", Socket);
  vi.stubGlobal(
    "AudioWorkletNode",
    class {
      port = { onmessage: null, postMessage: vi.fn() };
      constructor() {
        ports.push(this.port);
      }
      connect = (n: unknown) => n;
      disconnect = vi.fn();
    },
  );
  const track = { readyState: "live", stop: vi.fn() };
  const getUserMedia = vi.fn(async () => ({ getTracks: () => [track], getAudioTracks: () => [track] }));
  Object.defineProperty(navigator, "mediaDevices", { configurable: true, value: { getUserMedia } });
  const onAudio = vi.fn();
  const d = new Dictation({ onText: vi.fn(), onDone: vi.fn(), onError: vi.fn(), onAudio });
  await d.start();
  expect(ports).toHaveLength(1);
  // The first graph stays silent: after two seconds the microphone and the
  // context are let go, so their graph goes, and both open anew.
  await vi.advanceTimersByTimeAsync(2000);
  expect(ports).toHaveLength(2);
  expect(contexts[0].closed).toBe(true);
  expect(contexts).toHaveLength(2);
  expect(track.stop).toHaveBeenCalled();
  expect(getUserMedia).toHaveBeenCalledTimes(2);
  expect(sent.some((m) => typeof m === "string" && m.includes("reopening the microphone"))).toBe(true);
  track.stop.mockClear();
  // The new one delivers: audio flows, and onAudio says so once.
  ports[1].onmessage!({ data: new ArrayBuffer(4) });
  ports[1].onmessage!({ data: new ArrayBuffer(4) });
  expect(onAudio).toHaveBeenCalledOnce();
  expect(sent.filter((m) => m instanceof ArrayBuffer)).toHaveLength(2);
  // Its worklet never answers the flush: stop still ends.
  d.stop();
  await vi.advanceTimersByTimeAsync(300);
  expect(sent).toContain("stop");
  expect(track.stop).toHaveBeenCalled();
  vi.useRealTimers();
});

it("creates and resumes the audio context inside the tap, before the permission prompt", async () => {
  const order: string[] = [];
  let grant: (stream: MediaStream) => void = () => {};
  class Context {
    state = "suspended";
    audioWorklet = { addModule: vi.fn(async () => order.push("worklet")) };
    constructor() {
      order.push("context");
    }
    resume = vi.fn(async () => {
      order.push("resume");
      this.state = "running";
    });
    close = vi.fn(async () => {});
    createMediaStreamSource = () => ({ connect: (n: unknown) => n });
    createGain = () => ({ gain: { value: 1 }, connect: (n: unknown) => n });
    destination = {};
  }
  class Socket {
    static OPEN = 1;
    static CONNECTING = 0;
    readyState = 0;
    binaryType = "";
    onopen = null;
    onmessage = null;
    onclose = null;
    send = vi.fn();
    close = vi.fn();
    addEventListener = vi.fn();
  }
  vi.stubGlobal("AudioContext", Context);
  vi.stubGlobal("WebSocket", Socket);
  vi.stubGlobal(
    "AudioWorkletNode",
    class {
      port = { onmessage: null, postMessage: vi.fn() };
      connect = (n: unknown) => n;
      disconnect = vi.fn();
    },
  );
  Object.defineProperty(navigator, "mediaDevices", {
    configurable: true,
    value: {
      getUserMedia: () => {
        order.push("permission asked");
        return new Promise<MediaStream>((resolve) => (grant = resolve));
      },
    },
  });
  const dictation = new Dictation({ onText: vi.fn(), onDone: vi.fn(), onError: vi.fn() });
  const started = dictation.start();
  // Everything a mobile browser needs inside the gesture happened synchronously.
  expect(order.slice(0, 2)).toEqual(["context", "resume"]);
  expect(order).toContain("permission asked");
  grant({ getTracks: () => [] } as unknown as MediaStream);
  await started;
  dictation.cancel();
});

it("on Firefox for Android opens, lets go and opens again before building the graph", async () => {
  vi.resetModules();
  vi.stubGlobal("navigator", {
    ...navigator,
    userAgent: "Mozilla/5.0 (Android 17; Mobile; rv:160.0) Gecko/160.0 Firefox/160.0",
  });
  const { Dictation: Fresh } = await import("./dictation");
  const contexts: { closed: boolean }[] = [];
  const nodes: unknown[] = [];
  const sent: unknown[] = [];
  class Context {
    state = "suspended";
    closed = false;
    audioWorklet = { addModule: vi.fn(async () => {}) };
    destination = {};
    constructor() {
      contexts.push(this);
    }
    resume = vi.fn(async () => {});
    close = vi.fn(async () => {
      this.closed = true;
    });
    addEventListener = vi.fn();
    createMediaStreamSource = () => ({ connect: (n: unknown) => n });
    createGain = () => ({ gain: { value: 1 }, connect: (n: unknown) => n });
  }
  vi.stubGlobal("AudioContext", Context);
  vi.stubGlobal(
    "WebSocket",
    class {
      static OPEN = 1;
      static CONNECTING = 0;
      readyState = 1;
      binaryType = "";
      onopen = null;
      onmessage = null;
      onclose = null;
      send = vi.fn((d: unknown) => sent.push(d));
      close = vi.fn();
      addEventListener = vi.fn();
    },
  );
  vi.stubGlobal(
    "AudioWorkletNode",
    class {
      port = { onmessage: null, postMessage: vi.fn() };
      constructor() {
        nodes.push(this);
      }
      connect = (n: unknown) => n;
      disconnect = vi.fn();
    },
  );
  const tracks: { stop: ReturnType<typeof vi.fn> }[] = [];
  const getUserMedia = vi.fn(async () => {
    const track = { readyState: "live", stop: vi.fn() };
    tracks.push(track);
    return { getTracks: () => [track], getAudioTracks: () => [track] };
  });
  vi.stubGlobal("navigator", { ...navigator, mediaDevices: { getUserMedia } });
  const d = new Fresh({ onText: vi.fn(), onDone: vi.fn(), onError: vi.fn() });
  await d.start();
  await vi.waitFor(() => expect(nodes).toHaveLength(1));
  // The first microphone and context were let go before any graph was built.
  expect(getUserMedia).toHaveBeenCalledTimes(2);
  expect(tracks[0].stop).toHaveBeenCalled();
  expect(tracks[1].stop).not.toHaveBeenCalled();
  expect(contexts).toHaveLength(2);
  expect(contexts[0].closed).toBe(true);
  expect(sent.some((m) => typeof m === "string" && m.includes("throwaway"))).toBe(true);
  d.cancel();
});
