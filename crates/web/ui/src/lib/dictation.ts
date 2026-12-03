/**
 * Dictation into the composer (docs/specs/speech.md): the microphone,
 * downsampled to 16 kHz PCM in an AudioWorklet, streamed over a WebSocket to
 * the host's recogniser; its text comes back on the same socket.
 */

export type DictationHandlers = {
  /** After every pass: final text so far and the guess at the rest. */
  onText: (committed: string, tentative: string) => void;
  /** The final text; nothing follows. */
  onDone: (text: string) => void;
  onError: (message: string) => void;
  /** Audio is flowing: the first frame went to the server. */
  onAudio?: () => void;
  /**
   * The browser has not started audio and will only for a tap (Firefox for
   * Android): call resumeAudio() from the next tap.
   */
  onStalled?: () => void;
};

/** This bundle, for the server's per-dictation log. */
const BUILD = typeof __BRUH_BUILD__ === "string" ? __BRUH_BUILD__ : "dev";
declare const __BRUH_BUILD__: string;

/** Why dictation cannot run in this page, or null when it can. */
export function dictationUnavailable(): string | null {
  if (typeof window === "undefined") return "Dictation needs a browser";
  if (!window.isSecureContext)
    return "Dictation needs HTTPS or localhost: browsers only allow microphones in a secure context";
  if (!navigator.mediaDevices?.getUserMedia || typeof AudioWorkletNode === "undefined")
    return "This browser cannot record audio";
  return null;
}

/**
 * How long an open microphone may deliver nothing before the page lets go of
 * it and the context and opens both again, and how often it does that before
 * asking for a tap. A phone's Firefox takes about half a second to start.
 */
const NO_AUDIO_MS = 2000;
const REOPENS = 2;

/**
 * Firefox for Android: the first opening often delivers nothing for seconds,
 * while an opening right after letting go of one starts in about 0.7 s, so
 * every dictation opens once, lets go, and opens again. An experiment: the
 * server's log shows whether it pays (docs/specs/speech.md).
 */
const THROWAWAY =
  typeof navigator !== "undefined" && /Android/.test(navigator.userAgent) && /Firefox\//.test(navigator.userAgent);

/** When this page last let go of a microphone, for the server's log. */
let lastEnded = 0;

const AUDIO: MediaTrackConstraints = {
  // Voice processing on: Firefox for Android without it hands over the
  // microphone unamplified, near silence (median -84 dBFS measured on a
  // Galaxy S24), while Chrome amplifies regardless.
  channelCount: 1,
  echoCancellation: true,
  noiseSuppression: true,
  autoGainControl: true,
};

export class Dictation {
  private socket: WebSocket | null = null;
  private context: AudioContext | null = null;
  private stream: MediaStream | null = null;
  private node: AudioWorkletNode | null = null;
  private queued: ArrayBuffer[] = [];
  private finished = false;
  private stopping = false;
  private stopSent = false;
  /** When the tap came, for the timings in client events. */
  private tapped = 0;
  /** Bumped by every opening: an older one's callbacks see it and stand down. */
  private generation = 0;
  /** Whether this dictation's throwaway opening is done (Firefox for Android). */
  private warmed = !THROWAWAY;

  constructor(private handlers: DictationHandlers) {}

  /**
   * Call from the tap or key that starts dictation, and do not await anything
   * before it: mobile browsers only let an AudioContext run when it is created
   * and resumed inside a user gesture. One made after the permission prompt
   * starts suspended, and no audio flows until some later tap wakes it.
   */
  async start() {
    this.tapped = performance.now();
    const context = new AudioContext();
    this.context = context;
    void context.resume();
    const scheme = location.protocol === "https:" ? "wss:" : "ws:";
    const socket = new WebSocket(`${scheme}//${location.host}/api/speech`);
    socket.binaryType = "arraybuffer";
    this.socket = socket;
    socket.onopen = () => {
      for (const chunk of this.queued) socket.send(chunk);
      this.queued = [];
    };
    socket.onmessage = (event) => {
      if (typeof event.data !== "string") return;
      const message = JSON.parse(event.data);
      if (message.type === "text") this.handlers.onText(message.committed, message.tentative);
      else if (message.type === "done") this.end(() => this.handlers.onDone(message.text));
      else if (message.type === "error") this.end(() => this.handlers.onError(message.message));
    };
    socket.onclose = (event) => {
      if (!this.finished)
        this.end(() =>
          this.handlers.onError(event.reason || "The dictation connection closed"),
        );
    };
    await this.open(context, 0);
  }

  /**
   * The microphone into `context`. A context that is not running yet is left
   * to start, however long it takes: in Firefox the page's contexts and its
   * microphone share one graph, whose audio starts only now, and closing a
   * context while it starts is what stalled that graph for seconds.
   */
  private async open(context: AudioContext, attempt: number) {
    const generation = ++this.generation;
    const worklet = context.audioWorklet.addModule("/dictation-worklet.js");
    try {
      const stream = await navigator.mediaDevices.getUserMedia({ audio: AUDIO });
      if (this.finished || generation !== this.generation) {
        stream.getTracks().forEach((track) => track.stop());
        return;
      }
      this.stream = stream;
      if (!this.warmed) {
        // The throwaway: let go at once and open again, as a reopen does.
        this.warmed = true;
        this.report("microphone open; throwaway, reopening", { context: context.state, sinceLast: this.sinceLast(), ua: navigator.userAgent });
        void this.reopen(0);
        return;
      }
      // Allowed now even without a gesture: the page is capturing.
      void context.resume().catch(() => {});
      this.report("microphone open", {
        attempt,
        context: context.state,
        ...(attempt === 0 && !THROWAWAY ? { sinceLast: this.sinceLast() } : {}),
        settings: stream.getAudioTracks()[0]?.getSettings?.(),
      });
      await worklet;
      if (this.finished || generation !== this.generation) return;
      this.build(context, attempt, generation);
    } catch (error) {
      if (generation !== this.generation) return;
      const message =
        error instanceof DOMException && error.name === "NotAllowedError"
          ? "Microphone access was refused"
          : String(error instanceof Error ? error.message : error);
      this.end(() => this.handlers.onError(message));
    }
  }

  /**
   * The audio graph on the open microphone. Firefox on Android sometimes
   * never starts it: no frames, the track live. A second tap always worked,
   * because it began with a new graph, so when no audio comes this lets go
   * of the microphone and the context, which takes the graph with them, and
   * opens both again.
   */
  private build(context: AudioContext, attempt: number, generation: number) {
    const stream = this.stream;
    if (!stream) return;
    const source = context.createMediaStreamSource(stream);
    const node = new AudioWorkletNode(context, "pcm-16k");
    this.node = node;
    let frames = 0;
    const report = (event: string) =>
      this.report(event, {
        attempt,
        context: context.state,
        rate: context.sampleRate,
        frames,
        track: stream.getAudioTracks()[0]?.readyState,
      });
    context.addEventListener("statechange", () => report("statechange"));
    node.port.onmessage = (event) => {
      if (event.data instanceof ArrayBuffer && !frames++) {
        report("first audio");
        this.handlers.onAudio?.();
      }
      if (event.data === "flushed") {
        this.stopped();
      } else if (event.data instanceof ArrayBuffer) {
        this.send(event.data);
      }
    };
    // A silent path to the speakers keeps every browser pulling the graph.
    const mute = context.createGain();
    mute.gain.value = 0;
    source.connect(node).connect(mute).connect(context.destination);
    setTimeout(() => {
      if (this.finished || this.stopping || frames || generation !== this.generation) return;
      if (attempt >= REOPENS) {
        report("no audio; waiting for a tap");
        this.handlers.onStalled?.();
        return;
      }
      report("no audio; reopening the microphone");
      void this.reopen(attempt + 1);
    }, NO_AUDIO_MS);
  }

  /**
   * Let go of the microphone and the context, so that their graph goes, then
   * open both anew. The old context must be closed before the new one is
   * made, or the new one joins the old graph.
   */
  private async reopen(attempt: number) {
    const generation = ++this.generation;
    const old = this.context;
    this.node?.disconnect();
    this.node = null;
    this.stream?.getTracks().forEach((track) => track.stop());
    this.stream = null;
    this.context = null;
    await old?.close().catch(() => {});
    if (this.finished || this.stopping || generation !== this.generation) return;
    const context = new AudioContext();
    this.context = context;
    void context.resume().catch(() => {});
    await this.open(context, attempt);
  }

  /** A client event for the server's log of this dictation. */
  private report(event: string, detail: Record<string, unknown> = {}) {
    this.send(
      JSON.stringify({
        type: "client",
        event,
        ms: Math.round(performance.now() - this.tapped),
        ...detail,
        ...(event === "microphone open" && !detail.attempt ? { ua: navigator.userAgent } : {}),
        build: BUILD,
      }),
    );
  }

  private send(data: ArrayBuffer | string) {
    const socket = this.socket;
    if (!socket) return;
    if (socket.readyState === WebSocket.OPEN) socket.send(data);
    else if (socket.readyState === WebSocket.CONNECTING && data instanceof ArrayBuffer)
      this.queued.push(data);
    else if (socket.readyState === WebSocket.CONNECTING) {
      socket.addEventListener("open", () => socket.send(data), { once: true });
    }
  }

  /**
   * From a tap, when onStalled said so: the same new start, from the gesture.
   */
  resumeAudio() {
    if (this.finished || this.stopping) return;
    this.report("tapped to start audio", { context: this.context?.state });
    void this.reopen(REOPENS);
  }

  /** From any later gesture: let audio start if the browser held it back. */
  nudge() {
    if (this.context?.state === "suspended") void this.context.resume().catch(() => {});
  }

  /** Stop listening; the final text follows through onDone. */
  stop() {
    if (this.stopping || this.finished) return;
    this.stopping = true;
    // Whatever is still opening stands down.
    this.generation++;
    if (this.node) {
      this.node.port.postMessage("flush");
      // A suspended graph never answers the flush.
      setTimeout(() => this.stopped(), 300);
    } else this.stopped();
  }

  /** The end of the audio: once, after the flush or instead of it. */
  private stopped() {
    if (this.finished || this.stopSent) return;
    this.stopSent = true;
    this.send("stop");
    this.release();
  }

  /** Discard: no final text, no more callbacks. */
  cancel() {
    this.finished = true;
    this.release();
    this.socket?.close();
  }

  private end(report: () => void) {
    if (this.finished) return;
    this.finished = true;
    this.release();
    this.socket?.close();
    report();
  }

  /** Milliseconds since this page last let go of a microphone, or null. */
  private sinceLast() {
    return lastEnded ? Math.round(this.tapped - lastEnded) : null;
  }

  private release() {
    if (this.stream) lastEnded = performance.now();
    this.stream?.getTracks().forEach((track) => track.stop());
    this.stream = null;
    this.node?.disconnect();
    this.node = null;
    void this.context?.close();
    this.context = null;
  }
}
