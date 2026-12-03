/** The signalling a stream needs, bound to one conversation's browser. */
export type StreamRpc = {
  start(tab: string): Promise<{ streamId: string; offerSdp: string }>;
  answer(streamId: string, answerSdp: string): Promise<unknown>;
  switchTab(streamId: string, tab: string): Promise<unknown>;
  stop(streamId: string): Promise<unknown>;
};

/** What a stream uses of `RTCPeerConnection`. */
export type Peer = {
  readonly iceGatheringState: RTCIceGatheringState;
  readonly connectionState: RTCPeerConnectionState;
  readonly localDescription: { sdp: string } | null;
  setRemoteDescription(description: RTCSessionDescriptionInit): Promise<void>;
  createAnswer(): Promise<RTCSessionDescriptionInit>;
  setLocalDescription(description: RTCSessionDescriptionInit): Promise<void>;
  addEventListener(type: "track", listener: (event: { streams: readonly MediaStream[]; track: MediaStreamTrack }) => void): void;
  addEventListener(type: "icegatheringstatechange" | "connectionstatechange", listener: () => void): void;
  removeEventListener(type: "icegatheringstatechange", listener: () => void): void;
  close(): void;
};

export type LiveState = "idle" | "connecting" | "live" | "failed";

export const ICE_GATHER_MS = 2500;
/**
 * From asking for an offer to sending the answer: Firefox's own ICE wait of
 * up to 2.5 s, ours, and two round trips.
 */
export const SETUP_TIMEOUT_MS = 15000;
/** A stream answered this long ago that has not shown a frame is not going to. */
export const RENDER_TIMEOUT_MS = 5000;
/** A disconnected peer often reconnects by itself; give it this long. */
export const DISCONNECT_GRACE_MS = 3000;
export const RETRY_DELAYS_MS = [3000, 10000, 30000, 60000];

/** Resolves once ICE gathering completes, or after `ms` with what there is. */
export function iceGathered(peer: Peer, ms: number): Promise<void> {
  if (peer.iceGatheringState === "complete") return Promise.resolve();
  return new Promise((resolve) => {
    const done = () => {
      clearTimeout(timer);
      peer.removeEventListener("icegatheringstatechange", changed);
      resolve();
    };
    const changed = () => {
      if (peer.iceGatheringState === "complete") done();
    };
    const timer = setTimeout(done, ms);
    peer.addEventListener("icegatheringstatechange", changed);
  });
}

type Session = {
  id: number;
  streamId?: string;
  peer?: Peer;
  /** The answer was accepted: tab switches can go to the stream. */
  answered: boolean;
  /** The tab the stream shows, as far as a finished switch says. */
  tab: string;
  /** A switch is in flight; another waits for it. */
  switching: boolean;
  /** Setup, then the first frame. */
  timer?: ReturnType<typeof setTimeout>;
  graceTimer?: ReturnType<typeof setTimeout>;
};

/**
 * Native WebRTC video of one browser, wanted or not. Firefox offers, this
 * answers; a stream that fails, or shows nothing in time, is closed and tried
 * again later, and meanwhile the caller shows frames.
 */
export class LiveStream {
  state: LiveState = "idle";
  /** Why the last stream failed. */
  error: string | null = null;
  private session: Session | null = null;
  private generation = 0;
  private failures = 0;
  private retryTimer?: ReturnType<typeof setTimeout>;
  private wanted = false;
  private tab = "";

  constructor(
    private readonly options: {
      rpc: StreamRpc;
      createPeer: () => Peer;
      /** The video to show, or null when there is none. */
      onStream: (stream: MediaStream | null) => void;
      onState: (state: LiveState, error: string | null) => void;
    },
  ) {}

  /** Whether a stream is wanted now, and of which tab. */
  set(wanted: boolean, tab: string): void {
    this.tab = tab;
    if (!wanted) {
      this.wanted = false;
      this.failures = 0;
      clearTimeout(this.retryTimer);
      this.retryTimer = undefined;
      this.teardown();
      this.setState("idle", null);
      return;
    }
    if (this.session) void this.follow(this.session);
    if (this.wanted) return;
    this.wanted = true;
    if (!this.session && this.retryTimer === undefined) void this.connect();
  }

  /** The video element drew a frame of the stream. */
  rendered(): void {
    const session = this.session;
    if (!session || this.state === "live") return;
    clearTimeout(session.timer);
    this.failures = 0;
    this.setState("live", null);
  }

  /** Try again now, forgetting earlier failures. */
  retry(): void {
    if (!this.wanted) return;
    clearTimeout(this.retryTimer);
    this.retryTimer = undefined;
    this.failures = 0;
    this.teardown();
    void this.connect();
  }

  dispose(): void {
    this.set(false, this.tab);
  }

  private setState(state: LiveState, error: string | null): void {
    if (state === this.state && error === this.error) return;
    this.state = state;
    this.error = error;
    this.options.onState(state, error);
  }

  private current(id: number): boolean {
    return this.session?.id === id;
  }

  /** Fail `session` unless something has happened by `ms` from now. */
  private deadline(session: Session, ms: number, message: string): void {
    clearTimeout(session.timer);
    session.timer = setTimeout(() => this.fail(session.id, new Error(message)), ms);
  }

  /**
   * Bring the stream to the wanted tab, one switch at a time. Each switch is
   * its own request, and requests in flight together can reach Firefox in
   * another order than they were sent, so only one is ever in flight, and
   * the last one sent is for the tab wanted now.
   */
  private async follow(session: Session): Promise<void> {
    if (session.switching || !session.answered || !session.streamId) return;
    session.switching = true;
    try {
      while (this.current(session.id) && session.tab !== this.tab) {
        const tab = this.tab;
        await this.options.rpc.switchTab(session.streamId, tab);
        session.tab = tab;
      }
    } catch (error) {
      this.fail(session.id, error);
    } finally {
      session.switching = false;
    }
  }

  private async connect(): Promise<void> {
    const { rpc, createPeer } = this.options;
    const session: Session = { id: ++this.generation, answered: false, tab: this.tab, switching: false };
    this.session = session;
    this.setState("connecting", null);
    this.deadline(session, SETUP_TIMEOUT_MS, "The live video could not be set up.");
    try {
      const offer = await rpc.start(session.tab);
      if (!this.current(session.id)) {
        rpc.stop(offer.streamId).catch(() => {});
        return;
      }
      session.streamId = offer.streamId;
      const peer = createPeer();
      session.peer = peer;
      peer.addEventListener("track", (event) => {
        if (!this.current(session.id)) return;
        const stream = event.streams[0] ?? (typeof MediaStream === "undefined" ? null : new MediaStream([event.track]));
        this.options.onStream(stream);
      });
      peer.addEventListener("connectionstatechange", () => this.connectionChanged(session));
      await peer.setRemoteDescription({ type: "offer", sdp: offer.offerSdp });
      const answer = await peer.createAnswer();
      await peer.setLocalDescription(answer);
      // Firefox's offer is complete, and so must the answer be: there is no
      // trickle channel. Read only once gathering is over.
      await iceGathered(peer, ICE_GATHER_MS);
      if (!this.current(session.id)) return;
      await rpc.answer(offer.streamId, peer.localDescription?.sdp ?? answer.sdp ?? "");
      if (!this.current(session.id)) return;
      session.answered = true;
      if (this.state !== "live") this.deadline(session, RENDER_TIMEOUT_MS, "The live video did not start.");
      // The tab changed while the stream was being set up.
      await this.follow(session);
    } catch (error) {
      this.fail(session.id, error);
    }
  }

  private connectionChanged(session: Session): void {
    if (!this.current(session.id) || !session.peer) return;
    const state = session.peer.connectionState;
    if (state === "failed" || state === "closed") {
      this.fail(session.id, new Error("The live video connection failed."));
    } else if (state === "disconnected") {
      session.graceTimer ??= setTimeout(
        () => this.fail(session.id, new Error("The live video connection was lost.")),
        DISCONNECT_GRACE_MS,
      );
    } else if (state === "connected") {
      clearTimeout(session.graceTimer);
      session.graceTimer = undefined;
    }
  }

  private fail(id: number, error: unknown): void {
    if (!this.current(id)) return;
    this.teardown();
    this.setState("failed", error instanceof Error ? error.message : String(error));
    if (!this.wanted) return;
    const delay = RETRY_DELAYS_MS[Math.min(this.failures, RETRY_DELAYS_MS.length - 1)];
    this.failures++;
    this.retryTimer = setTimeout(() => {
      this.retryTimer = undefined;
      if (this.wanted && !this.session) void this.connect();
    }, delay);
  }

  private teardown(): void {
    const session = this.session;
    if (!session) return;
    this.session = null;
    clearTimeout(session.timer);
    clearTimeout(session.graceTimer);
    session.peer?.close();
    if (session.streamId) this.options.rpc.stop(session.streamId).catch(() => {});
    this.options.onStream(null);
  }
}
