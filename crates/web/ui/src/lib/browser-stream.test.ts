import { afterEach, beforeEach, expect, it, vi } from "vitest";
import {
  DISCONNECT_GRACE_MS,
  ICE_GATHER_MS,
  iceGathered,
  LiveStream,
  RENDER_TIMEOUT_MS,
  RETRY_DELAYS_MS,
  SETUP_TIMEOUT_MS,
  type LiveState,
  type Peer,
  type StreamRpc,
} from "./browser-stream";

class FakePeer {
  iceGatheringState: RTCIceGatheringState = "new";
  connectionState: RTCPeerConnectionState = "new";
  localDescription: { sdp: string } | null = null;
  remote: RTCSessionDescriptionInit | null = null;
  closed = false;
  /** Gathering ends this long after the answer is set; never when null. */
  static gatherMs: number | null = 10;
  listeners = new Map<string, ((event?: unknown) => void)[]>();
  async setRemoteDescription(description: RTCSessionDescriptionInit) {
    this.remote = description;
  }
  async createAnswer() {
    return { type: "answer" as const, sdp: "answer" };
  }
  async setLocalDescription(description: RTCSessionDescriptionInit) {
    // As in a browser: the candidates join the description as they are found.
    this.localDescription = { sdp: description.sdp ?? "" };
    this.iceGatheringState = "gathering";
    if (FakePeer.gatherMs !== null) setTimeout(() => this.gathered(), FakePeer.gatherMs);
  }
  gathered() {
    this.localDescription = { sdp: `${this.localDescription?.sdp}+candidates` };
    this.iceGatheringState = "complete";
    this.emit("icegatheringstatechange");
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

let peers: FakePeer[];
let rpc: { [K in keyof StreamRpc]: ReturnType<typeof vi.fn> };
let streams: (MediaStream | null)[];
let states: [LiveState, string | null][];
let live: LiveStream;
let offers = 0;

beforeEach(() => {
  vi.useFakeTimers();
  FakePeer.gatherMs = 10;
  peers = [];
  streams = [];
  states = [];
  offers = 0;
  rpc = {
    start: vi.fn(async () => ({ streamId: `s${++offers}`, offerSdp: `offer${offers}` })),
    answer: vi.fn(async () => ({})),
    switchTab: vi.fn(async () => ({})),
    stop: vi.fn(async () => ({})),
  };
  live = new LiveStream({
    rpc: rpc as unknown as StreamRpc,
    createPeer: () => {
      const peer = new FakePeer();
      peers.push(peer);
      return peer as unknown as Peer;
    },
    onStream: (stream) => streams.push(stream),
    onState: (state, error) => states.push([state, error]),
  });
});
afterEach(() => {
  live.dispose();
  vi.useRealTimers();
});

const media = { id: "m" } as unknown as MediaStream;
/** Asks for a stream, lets it be set up and answered, and gives it a track. */
async function connect(tab = "t1") {
  live.set(true, tab);
  await vi.advanceTimersByTimeAsync(20);
  peers.at(-1)!.emit("track", { streams: [media], track: {} });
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

it("answers Firefox's offer once ICE is gathered and is live when a frame shows", async () => {
  await connect();
  expect(rpc.start).toHaveBeenCalledWith("t1");
  expect(peers[0].remote).toEqual({ type: "offer", sdp: "offer1" });
  // Read after gathering: the candidates are in it.
  expect(rpc.answer).toHaveBeenCalledWith("s1", "answer+candidates");
  expect(streams).toEqual([media]);
  expect(live.state).toBe("connecting");
  live.rendered();
  expect(states).toEqual([["connecting", null], ["live", null]]);
});

it("answers with what it has when ICE gathering never completes, and can still go live", async () => {
  FakePeer.gatherMs = null;
  live.set(true, "t1");
  await vi.advanceTimersByTimeAsync(ICE_GATHER_MS - 1);
  expect(rpc.answer).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(1);
  expect(rpc.answer).toHaveBeenCalledWith("s1", "answer");
  // The render deadline counts from the answer, not from asking for the offer.
  await vi.advanceTimersByTimeAsync(RENDER_TIMEOUT_MS - 1);
  expect(live.state).toBe("connecting");
  live.rendered();
  expect(live.state).toBe("live");
});

it("resolves ICE at once when gathering is already complete", async () => {
  const peer = new FakePeer();
  peer.iceGatheringState = "complete";
  await expect(iceGathered(peer as unknown as Peer, 1)).resolves.toBeUndefined();
});

it("gives up on video that never renders, stops the stream and tries again later", async () => {
  await connect();
  // Answered at 10 ms: five seconds from then.
  await vi.advanceTimersByTimeAsync(RENDER_TIMEOUT_MS - 11);
  expect(live.state).toBe("connecting");
  await vi.advanceTimersByTimeAsync(1);
  expect(states.at(-1)).toEqual(["failed", "The live video did not start."]);
  expect(peers[0].closed).toBe(true);
  expect(rpc.stop).toHaveBeenCalledWith("s1");
  expect(streams.at(-1)).toBeNull();
  await vi.advanceTimersByTimeAsync(RETRY_DELAYS_MS[0] - 1);
  expect(rpc.start).toHaveBeenCalledOnce();
  await vi.advanceTimersByTimeAsync(1);
  expect(rpc.start).toHaveBeenCalledTimes(2);
  // The second failure waits longer.
  await vi.advanceTimersByTimeAsync(10 + RENDER_TIMEOUT_MS);
  expect(live.state).toBe("failed");
  await vi.advanceTimersByTimeAsync(RETRY_DELAYS_MS[1] - 1);
  expect(rpc.start).toHaveBeenCalledTimes(2);
  await vi.advanceTimersByTimeAsync(1);
  expect(rpc.start).toHaveBeenCalledTimes(3);
});

it("stays live past the setup deadline, which the answer replaced", async () => {
  await connect();
  live.rendered();
  await vi.advanceTimersByTimeAsync(SETUP_TIMEOUT_MS + RENDER_TIMEOUT_MS);
  expect(live.state).toBe("live");
  expect(peers[0].closed).toBe(false);
});

it("stays live when video shows before the answer is accepted", async () => {
  const answer = deferred();
  rpc.answer.mockImplementationOnce(() => answer.promise);
  live.set(true, "t1");
  await vi.advanceTimersByTimeAsync(20);
  peers[0].emit("track", { streams: [media], track: {} });
  live.rendered();
  answer.resolve({});
  await vi.advanceTimersByTimeAsync(RENDER_TIMEOUT_MS + 1);
  expect(live.state).toBe("live");
  await vi.advanceTimersByTimeAsync(SETUP_TIMEOUT_MS);
  expect(live.state).toBe("live");
});

it("waits the longest delay between tries once failures run past the list", async () => {
  rpc.start.mockRejectedValue(new Error("busy"));
  live.set(true, "t1");
  await vi.advanceTimersByTimeAsync(0);
  for (let failure = 0; failure < RETRY_DELAYS_MS.length + 2; failure++) {
    const calls = rpc.start.mock.calls.length;
    const delay = RETRY_DELAYS_MS[Math.min(failure, RETRY_DELAYS_MS.length - 1)];
    await vi.advanceTimersByTimeAsync(delay - 1);
    expect(rpc.start).toHaveBeenCalledTimes(calls);
    await vi.advanceTimersByTimeAsync(1);
    expect(rpc.start).toHaveBeenCalledTimes(calls + 1);
  }
});

it("gives up on a setup that never finishes", async () => {
  rpc.start.mockImplementationOnce(() => new Promise(() => {}));
  live.set(true, "t1");
  await vi.advanceTimersByTimeAsync(SETUP_TIMEOUT_MS - 1);
  expect(live.state).toBe("connecting");
  await vi.advanceTimersByTimeAsync(1);
  expect(states.at(-1)).toEqual(["failed", "The live video could not be set up."]);
});

it("retries soon after a stream that was live drops, whatever failed before", async () => {
  rpc.start.mockRejectedValueOnce(new Error("busy"));
  live.set(true, "t1");
  await vi.advanceTimersByTimeAsync(RETRY_DELAYS_MS[0]);
  await vi.advanceTimersByTimeAsync(20);
  peers[0].emit("track", { streams: [media], track: {} });
  live.rendered();
  peers[0].connection("failed");
  expect(rpc.start).toHaveBeenCalledTimes(2);
  // Rendering forgot the earlier failure: the first delay, not the second.
  await vi.advanceTimersByTimeAsync(RETRY_DELAYS_MS[0]);
  expect(rpc.start).toHaveBeenCalledTimes(3);
});

it("fails at once when the connection fails or closes, and after a grace period when it drops", async () => {
  await connect();
  live.rendered();
  peers[0].connection("disconnected");
  await vi.advanceTimersByTimeAsync(DISCONNECT_GRACE_MS - 1000);
  peers[0].connection("connected");
  await vi.advanceTimersByTimeAsync(2000);
  expect(live.state).toBe("live");
  peers[0].connection("disconnected");
  await vi.advanceTimersByTimeAsync(DISCONNECT_GRACE_MS);
  expect(states.at(-1)).toEqual(["failed", "The live video connection was lost."]);
  expect(peers[0].closed).toBe(true);

  live.retry();
  await vi.advanceTimersByTimeAsync(20);
  live.rendered();
  peers[1].connection("failed");
  expect(states.at(-1)).toEqual(["failed", "The live video connection failed."]);
  expect(rpc.stop).toHaveBeenLastCalledWith("s2");

  live.retry();
  await vi.advanceTimersByTimeAsync(20);
  live.rendered();
  peers[2].connection("closed");
  expect(live.state).toBe("failed");
  expect(peers[2].closed).toBe(true);
});

it("ignores a track from a stream it has replaced", async () => {
  await connect();
  live.retry();
  await vi.advanceTimersByTimeAsync(20);
  const shown = streams.length;
  peers[0].emit("track", { streams: [{ id: "old" } as unknown as MediaStream], track: {} });
  expect(streams).toHaveLength(shown);
  expect(streams.at(-1)).toBeNull();
});

it("switches tabs on the open stream without renegotiating", async () => {
  await connect("t1");
  live.rendered();
  live.set(true, "t2");
  expect(rpc.switchTab).toHaveBeenCalledWith("s1", "t2");
  expect(rpc.start).toHaveBeenCalledOnce();
  // The same tab again is nothing to do.
  await vi.advanceTimersByTimeAsync(0);
  live.set(true, "t2");
  expect(rpc.switchTab).toHaveBeenCalledOnce();
});

it("switches one tab at a time and ends on the tab wanted last", async () => {
  await connect("t1");
  live.rendered();
  const first = deferred();
  rpc.switchTab.mockImplementationOnce(() => first.promise);
  live.set(true, "t2");
  live.set(true, "t3");
  live.set(true, "t4");
  // Requests in flight together can reach Firefox in another order.
  expect(rpc.switchTab.mock.calls).toEqual([["s1", "t2"]]);
  first.resolve({});
  await vi.advanceTimersByTimeAsync(0);
  expect(rpc.switchTab.mock.calls).toEqual([["s1", "t2"], ["s1", "t4"]]);

  // Back to where it is while a switch is in flight: nothing more to send.
  const second = deferred();
  rpc.switchTab.mockImplementationOnce(() => second.promise);
  live.set(true, "t5");
  live.set(true, "t4");
  second.resolve({});
  await vi.advanceTimersByTimeAsync(0);
  expect(rpc.switchTab.mock.calls.slice(2)).toEqual([["s1", "t5"], ["s1", "t4"]]);
});

it("switches to a tab picked while the stream was being set up", async () => {
  const answer = deferred();
  rpc.answer.mockImplementationOnce(() => answer.promise);
  live.set(true, "t1");
  await vi.advanceTimersByTimeAsync(20);
  live.set(true, "t2");
  expect(rpc.switchTab).not.toHaveBeenCalled();
  answer.resolve({});
  await vi.advanceTimersByTimeAsync(0);
  expect(rpc.switchTab.mock.calls).toEqual([["s1", "t2"]]);
});

it("fails the stream and tries again when a switch is refused", async () => {
  await connect("t1");
  live.rendered();
  rpc.switchTab.mockRejectedValueOnce(new Error("no such tab"));
  live.set(true, "t2");
  await vi.advanceTimersByTimeAsync(0);
  expect(states.at(-1)).toEqual(["failed", "no such tab"]);
  expect(peers[0].closed).toBe(true);
  await vi.advanceTimersByTimeAsync(RETRY_DELAYS_MS[0]);
  expect(rpc.start).toHaveBeenLastCalledWith("t2");
});

it("closes everything when no longer wanted, including a stream still being offered", async () => {
  await connect();
  live.set(false, "t1");
  expect(peers[0].closed).toBe(true);
  expect(rpc.stop).toHaveBeenCalledWith("s1");
  expect(live.state).toBe("idle");
  // Retrying something unwanted does nothing.
  live.retry();
  expect(rpc.start).toHaveBeenCalledOnce();

  const offer = deferred<{ streamId: string; offerSdp: string }>();
  rpc.start.mockImplementationOnce(() => offer.promise);
  live.set(true, "t1");
  live.set(false, "t1");
  offer.resolve({ streamId: "late", offerSdp: "x" });
  await vi.advanceTimersByTimeAsync(0);
  expect(rpc.stop).toHaveBeenCalledWith("late");
  expect(peers).toHaveLength(1);
  // No retry is pending once it is not wanted.
  await vi.advanceTimersByTimeAsync(RETRY_DELAYS_MS.at(-1)! * 2);
  expect(rpc.start).toHaveBeenCalledTimes(2);
});

it("falls back when the offer fails, saying why, and retries on request at once", async () => {
  rpc.start.mockRejectedValueOnce(new Error("WebRTC unavailable"));
  live.set(true, "t1");
  await vi.advanceTimersByTimeAsync(0);
  expect(states.at(-1)).toEqual(["failed", "WebRTC unavailable"]);
  expect(live.error).toBe("WebRTC unavailable");
  live.retry();
  expect(rpc.start).toHaveBeenCalledTimes(2);
  expect(states.at(-1)).toEqual(["connecting", null]);
});
