import {
  BrowserKey_Type,
  BrowserPointer_Type,
  type BrowserHistory,
} from "@/gen/bruh/web/v1/web_pb";
import { authenticationExpired } from "./auth";

/** One `BrowserInputEvent.kind`, as the client builds and coalesces it. */
export type InputEvent =
  | { case: "pointer"; value: { type: BrowserPointer_Type; x: number; y: number; button: number } }
  | { case: "wheel"; value: { x: number; y: number; deltaX: number; deltaY: number } }
  | { case: "key"; value: { type: BrowserKey_Type; key: string } }
  | { case: "text"; value: string }
  | { case: "navigate"; value: string }
  | { case: "history"; value: BrowserHistory }
  | { case: "selectTab"; value: string }
  | { case: "newTab"; value: { url: string } }
  | { case: "closeTab"; value: string };

export type Point = { x: number; y: number };
export type Size = { width: number; height: number };
export type Rect = { left: number; top: number; width: number; height: number };

const clamp = (n: number, min: number, max: number) => Math.min(max, Math.max(min, n));

/** Where `object-fit: contain` draws content of `content` size inside `box`. */
export function containRect(box: Rect, content: Size): Rect {
  if (!(content.width > 0 && content.height > 0 && box.width > 0 && box.height > 0)) return box;
  const scale = Math.min(box.width / content.width, box.height / content.height);
  const width = content.width * scale;
  const height = content.height * scale;
  return {
    left: box.left + (box.width - width) / 2,
    top: box.top + (box.height - height) / 2,
    width,
    height,
  };
}

/**
 * A client point as page CSS pixels. `box` is the media element's on-screen
 * box, zoom included; `content` its intrinsic size, which sets the letterbox.
 * Points in the letterbox clamp to the nearest edge and are not `inside`.
 */
export function toViewport(
  client: Point,
  box: Rect,
  content: Size,
  viewport: Size,
): Point & { inside: boolean } {
  const rect = containRect(box, content.width > 0 && content.height > 0 ? content : viewport);
  const fx = rect.width > 0 ? (client.x - rect.left) / rect.width : 0;
  const fy = rect.height > 0 ? (client.y - rect.top) / rect.height : 0;
  return {
    x: clamp(fx * viewport.width, 0, Math.max(0, viewport.width - 1)),
    y: clamp(fy * viewport.height, 0, Math.max(0, viewport.height - 1)),
    inside: fx >= 0 && fx <= 1 && fy >= 0 && fy <= 1,
  };
}

/** Page pixels per client pixel: how far a finger drag moves the page. */
export function pageScale(box: Rect, content: Size, viewport: Size): number {
  const rect = containRect(box, content.width > 0 && content.height > 0 ? content : viewport);
  return rect.width > 0 && viewport.width > 0 ? viewport.width / rect.width : 1;
}

export const WHEEL_LINE_PX = 40;

/** Wheel deltas in pixels, whatever unit the device reported them in. */
export function wheelPixels(
  e: { deltaX: number; deltaY: number; deltaMode: number },
  page: Size,
): { deltaX: number; deltaY: number } {
  // DOM_DELTA_LINE (Firefox mouse wheels) and DOM_DELTA_PAGE.
  const [x, y] =
    e.deltaMode === 1
      ? [WHEEL_LINE_PX, WHEEL_LINE_PX]
      : e.deltaMode === 2
        ? [(page.width || 800) * 0.9, (page.height || 600) * 0.9]
        : [1, 1];
  return { deltaX: e.deltaX * x, deltaY: e.deltaY * y };
}

export type KeyLike = {
  key: string;
  code?: string;
  ctrlKey?: boolean;
  altKey?: boolean;
  metaKey?: boolean;
  shiftKey?: boolean;
  repeat?: boolean;
  isComposing?: boolean;
  keyCode?: number;
  /** `getModifierState("AltGraph")`: Windows reports AltGr as Ctrl+Alt. */
  altGraph?: boolean;
};

const MODIFIERS = new Set(["Shift", "Control", "Alt", "Meta"]);
/** Local state only: the characters they produce arrive as text. */
const IGNORED = new Set(["CapsLock", "NumLock", "ScrollLock", "Fn", "FnLock", "AltGraph", "Hyper", "Super", "Symbol", "SymbolLock"]);
/** The IME or soft keyboard owns these; their text arrives by input or composition. */
const DEFERRED = new Set(["Process", "Unidentified", "Dead", ""]);

const press = (key: string): InputEvent[] => [
  { case: "key", value: { type: BrowserKey_Type.DOWN, key } },
  { case: "key", value: { type: BrowserKey_Type.UP, key } },
];
const withControl = (key: string): InputEvent[] => [
  { case: "key", value: { type: BrowserKey_Type.DOWN, key: "Control" } },
  ...press(key),
  { case: "key", value: { type: BrowserKey_Type.UP, key: "Control" } },
];

export function isPasteShortcut(e: KeyLike, mac: boolean): boolean {
  return (
    (!e.altKey && (mac ? e.metaKey : e.ctrlKey) && e.key.toLowerCase() === "v") ||
    (!!e.shiftKey && e.key === "Insert")
  );
}

/** Modifiers that turn typing into shortcuts; Shift only changes the characters. */
const CHORD_MODIFIERS = ["Control", "Alt", "Meta"];
/** With Option, a Mac moves or deletes by word; Linux spells that Control. */
const WORD_KEYS = new Set(["ArrowLeft", "ArrowRight", "Backspace", "Delete"]);
/**
 * With Command, a Mac moves to or deletes to the line's or document's edge.
 * Linux has keys for the moves; a delete selects to the edge first.
 */
const LINE_MOVES: Record<string, { key: string; control?: boolean; select?: string }> = {
  ArrowLeft: { key: "Home" },
  ArrowRight: { key: "End" },
  ArrowUp: { key: "Home", control: true },
  ArrowDown: { key: "End", control: true },
  Backspace: { key: "Backspace", select: "Home" },
  Delete: { key: "Delete", select: "End" },
};

/**
 * Keyboard events as browser input. Printable keys become text. Named keys
 * go down and are held until their key comes up; a shortcut is pressed down
 * and up at once, its modifiers held. The remote Firefox runs on Linux, so a
 * Mac's Command is its Control, except that Command with an arrow or delete
 * key is that key's line move there (Home, End, Control+Home, Control+End),
 * and Option with an arrow or delete key is Control's word move (Alt+Left
 * would be Back). Shift stays held through either, to select.
 *
 * Modifiers held in the remote browser follow what each key needs: text is
 * typed with Control, Alt and Meta up there, whatever is held here (AltGr is
 * Ctrl+Alt on Windows; Ctrl+V's text arrives while Control is down), and a
 * shortcut presses its modifiers again if typing let them go.
 */
export class KeyTracker {
  /** Keys sent down and not yet up: modifiers by name, others by physical key. */
  private held = new Map<string, string>();

  constructor(private readonly mac: boolean) {}

  private map(key: string): string {
    if (key === "OS") key = "Meta";
    return this.mac && key === "Meta" ? "Control" : key;
  }

  /** Control, Alt and Meta up in the remote browser, so text is just text. */
  private plain(): InputEvent[] {
    const events: InputEvent[] = [];
    for (const key of CHORD_MODIFIERS)
      if (this.held.delete(key)) events.push({ case: "key", value: { type: BrowserKey_Type.UP, key } });
    return events;
  }

  /** The modifiers a shortcut needs, down in the remote browser. */
  private chord(e: KeyLike): InputEvent[] {
    const wanted = new Set<string>();
    if (e.ctrlKey || (this.mac && e.metaKey)) wanted.add("Control");
    if (e.metaKey && !this.mac) wanted.add("Meta");
    if (e.altKey) wanted.add("Alt");
    const events: InputEvent[] = [];
    for (const key of CHORD_MODIFIERS)
      if (wanted.has(key) && !this.held.has(key)) {
        this.held.set(key, key);
        events.push({ case: "key", value: { type: BrowserKey_Type.DOWN, key } });
      }
    return events;
  }

  /** `handled`: the page this runs in must not act on the key too. */
  down(e: KeyLike): { events: InputEvent[]; handled: boolean } {
    if (e.isComposing || e.keyCode === 229 || DEFERRED.has(e.key)) return { events: [], handled: false };
    if (IGNORED.has(e.key)) return { events: [], handled: true };
    // The browser turns these into a paste event, which carries the text.
    if (isPasteShortcut(e, this.mac)) return { events: this.plain(), handled: false };
    const key = this.map(e.key);
    if (MODIFIERS.has(key)) {
      if (this.held.has(key)) return { events: [], handled: true };
      this.held.set(key, key);
      return { events: [{ case: "key", value: { type: BrowserKey_Type.DOWN, key } }], handled: true };
    }
    const line = this.mac && e.metaKey && !e.altKey && !e.ctrlKey ? LINE_MOVES[key] : undefined;
    if (line) {
      // Command is Control up there: let it go for the move.
      const events = this.plain();
      if (line.control) events.push(...withControl(line.key));
      else if (line.select) {
        const shift = this.held.has("Shift");
        if (!shift) events.push({ case: "key", value: { type: BrowserKey_Type.DOWN, key: "Shift" } });
        events.push(...press(line.select));
        if (!shift) events.push({ case: "key", value: { type: BrowserKey_Type.UP, key: "Shift" } });
        events.push(...press(line.key));
      } else events.push(...press(line.key));
      return { events, handled: true };
    }
    if (this.mac && e.altKey && !e.ctrlKey && !e.metaKey && WORD_KEYS.has(key))
      return { events: [...this.plain(), ...withControl(key)], handled: true };
    // A Mac's Option types characters; AltGr does everywhere.
    const command = !e.altGraph && (!!e.ctrlKey || !!e.metaKey || (!!e.altKey && !this.mac));
    if ([...e.key].length === 1 && !command)
      return { events: [...this.plain(), { case: "text", value: e.key }], handled: true };
    // A chord is pressed whole: macOS never reports a key coming up while
    // Command is held, which would leave it down in the remote browser.
    if (command) return { events: [...this.chord(e), ...press(key)], handled: true };
    this.held.set(e.code || e.key, key);
    return { events: [{ case: "key", value: { type: BrowserKey_Type.DOWN, key } }], handled: true };
  }

  up(e: KeyLike): { events: InputEvent[]; handled: boolean } {
    const mapped = this.map(e.key);
    const id = MODIFIERS.has(mapped) ? mapped : e.code || e.key;
    const key = this.held.get(id);
    if (key === undefined) return { events: [], handled: false };
    this.held.delete(id);
    return { events: [{ case: "key", value: { type: BrowserKey_Type.UP, key } }], handled: true };
  }

  /** Every held key up, for when focus leaves. */
  release(): InputEvent[] {
    const events = [...this.held.values()].map(
      (key): InputEvent => ({ case: "key", value: { type: BrowserKey_Type.UP, key } }),
    );
    this.held.clear();
    return events;
  }
}

export const keyPress = press;

/**
 * What changed in a text field, as typing: how many characters were erased
 * from the end, then what was typed. Soft keyboards report edits this way
 * rather than as keys.
 */
export function textEdit(before: string, after: string): InputEvent[] {
  let common = 0;
  while (common < before.length && common < after.length && before[common] === after[common]) common++;
  // Never split a surrogate pair.
  if (common > 0 && /[\uD800-\uDBFF]/.test(before[common - 1] ?? "")) common--;
  const events: InputEvent[] = [];
  for (let i = [...before.slice(common)].length; i > 0; i--) events.push(...press("Backspace"));
  after.slice(common).split(/\r?\n/).forEach((line, i) => {
    if (i > 0) events.push(...press("Enter"));
    if (line) events.push({ case: "text", value: line });
  });
  return events;
}

/**
 * The most typed text one event carries. The server refuses a text event
 * over 64 KiB, and with it the whole request, key-ups included.
 */
export const TEXT_CHUNK_BYTES = 16 * 1024;
/** Events in one request; the server takes at most 512. */
export const MAX_BATCH = 200;
/** The server's limit on an address. */
export const URL_BYTES = 8 * 1024;

export const utf8Length = (text: string) => new TextEncoder().encode(text).length;

/** `text` in pieces of at most `max` UTF-8 bytes, never splitting a character. */
export function splitText(text: string, max = TEXT_CHUNK_BYTES): string[] {
  const chunks: string[] = [];
  let chunk = "";
  let bytes = 0;
  for (const char of text) {
    const code = char.codePointAt(0) ?? 0;
    // A lone surrogate is encoded as U+FFFD, three bytes.
    const size = code < 0x80 ? 1 : code < 0x800 ? 2 : code < 0x10000 ? 3 : 4;
    if (bytes + size > max && chunk) {
      chunks.push(chunk);
      chunk = "";
      bytes = 0;
    }
    chunk += char;
    bytes += size;
  }
  if (chunk) chunks.push(chunk);
  return chunks;
}

/** At most `TEXT_CHUNK_BYTES` without counting: three bytes per UTF-16 unit is the most. */
const fits = (text: string) => text.length * 3 <= TEXT_CHUNK_BYTES || utf8Length(text) <= TEXT_CHUNK_BYTES;

/** The later of two adjacent events when they can be one, or null. */
export function coalesce(a: InputEvent, b: InputEvent): InputEvent | null {
  if (
    a.case === "pointer" && b.case === "pointer" &&
    a.value.type === BrowserPointer_Type.MOVE && b.value.type === BrowserPointer_Type.MOVE
  )
    return b;
  if (a.case === "wheel" && b.case === "wheel")
    return {
      case: "wheel",
      value: { x: b.value.x, y: b.value.y, deltaX: a.value.deltaX + b.value.deltaX, deltaY: a.value.deltaY + b.value.deltaY },
    };
  if (a.case === "text" && b.case === "text" && fits(a.value + b.value))
    return { case: "text", value: a.value + b.value };
  return null;
}

/**
 * Input on its way to one browser: one request at a time, everything queued
 * meanwhile in the next, in order. Moves, wheel turns and typing that queue
 * up behind each other merge; nothing is reordered. Text goes in pieces the
 * server accepts, and requests hold at most `MAX_BATCH` events.
 */
export class InputQueue {
  private queue: { tab: string; event: InputEvent }[] = [];
  private busy = false;
  private scheduled = false;
  private waiters: (() => void)[] = [];

  constructor(
    private readonly send: (tab: string, events: InputEvent[]) => Promise<unknown>,
    /** A request failed; its events are gone. Runs before the next is sent. */
    private readonly onError: (error: unknown) => void,
  ) {}

  push(event: InputEvent, tab: string): void {
    if (event.case === "text" && !fits(event.value)) {
      for (const value of splitText(event.value)) this.push({ case: "text", value }, tab);
      return;
    }
    const last = this.queue.at(-1);
    const merged = last && last.tab === tab ? coalesce(last.event, event) : null;
    if (last && merged) last.event = merged;
    else this.queue.push({ tab, event });
    // Events pushed together, a tap's move, down and up, go together.
    if (!this.busy && !this.scheduled) {
      this.scheduled = true;
      queueMicrotask(() => {
        this.scheduled = false;
        void this.pump();
      });
    }
  }

  /** Forget what has not been sent. */
  clear(): void {
    this.queue = [];
  }

  get pending(): number {
    return this.queue.length + (this.busy ? 1 : 0);
  }

  /** Resolves once everything pushed so far has been sent or failed. */
  idle(): Promise<void> {
    if (!this.busy && !this.scheduled && !this.queue.length) return Promise.resolve();
    return new Promise((resolve) => this.waiters.push(resolve));
  }

  private async pump(): Promise<void> {
    if (this.busy) return;
    this.busy = true;
    try {
      while (this.queue.length) {
        const tab = this.queue[0].tab;
        let n = 1;
        while (n < this.queue.length && n < MAX_BATCH && this.queue[n].tab === tab) n++;
        const batch = this.queue.splice(0, n).map((q) => q.event);
        try {
          await this.send(tab, batch);
        } catch (error) {
          this.onError(error);
        }
      }
    } finally {
      this.busy = false;
      const waiters = this.waiters;
      this.waiters = [];
      for (const resolve of waiters) resolve();
    }
  }
}

export type Frame = {
  kind: "frame";
  image: Blob;
  etag: string;
  width: number;
  height: number;
  /** From its headers to its last byte: the part of the request its size took. */
  transferMs?: number;
};
export type FrameResult =
  | Frame
  | { kind: "unchanged" }
  | { kind: "not-running" }
  | { kind: "error"; message: string };

/** About 30 frames a second at most. */
export const FRAME_INTERVAL_MS = 33;
export const UNCHANGED_DELAY_MS = 60;
export const NOT_RUNNING_DELAY_MS = 1000;
export const frameBackoff = (errors: number) => Math.min(2000, 250 * 2 ** errors);

/** What new frames may spend: bytes a second. */
export const FRAME_BUDGET = 400 * 1024;
/** JPEG qualities, best first. */
export const FRAME_QUALITIES = [80, 65, 50];
/** How long frames are measured at a quality before stepping down. */
export const STEP_DOWN_AFTER_MS = 1000;
/**
 * How long no frame may be held back, with new frames under half the budget,
 * before stepping up.
 */
export const STEP_UP_AFTER_MS = 3000;

/**
 * How fast new frames come and at what quality. Frames are the fallback for
 * links WebRTC cannot cross, often a phone's poor one, so they keep to
 * FRAME_BUDGET:
 *
 * - Only new frames count. An unchanged answer is a few bytes, and polling
 *   for changes keeps its own pace.
 * - After a new frame, the next request waits until the budget has paid for
 *   it: its size over the budget from when it was asked for, and never less
 *   than FRAME_INTERVAL_MS. A link slow enough to take longer than that
 *   already keeps to the budget, and nothing waits.
 * - Smaller frames before fewer. A frame was held back when its size, not
 *   the 30 a second ceiling or the request's fixed cost, set the pace of the
 *   request that found it new: the page kept changing faster than its frames
 *   could be shown. Size sets the pace through the budget's wait or through
 *   the transfer of the bytes over a slow link; a round trip, the capture
 *   and the draw cost the same at any quality, so a link that is merely far
 *   away holds nothing back. While most frames of the last STEP_DOWN_AFTER_MS
 *   were held back, quality steps down one. Only at the lowest does the
 *   budget go on slowing the rate. A page that changes now and then is never
 *   held back, however big its frames: an unchanged answer in between says
 *   nothing waited.
 * - A step re-encodes the page, so the next answer is a new frame even of a
 *   still page. That one costs a frame; it is held back only if its size
 *   (the budget's wait or its transfer) set its request's pace.
 * - Once STEP_UP_AFTER_MS at a quality have passed, and over the last
 *   STEP_UP_AFTER_MS no frame was held back and new frames spent under half
 *   the budget, a still page included, quality steps up one, so text is
 *   sharp again when the page settles. Both, because a slow link spends
 *   little while its bytes still set the pace.
 *
 * Each step measures afresh: the next waits a whole window at the new
 * quality, so nothing from before it counts. A step is decided on a frame or
 * a request and applies from the next request.
 */
export class FramePacer {
  private level = 0;
  private frames: { at: number; bytes: number; paced: boolean }[] = [];
  private changed: number;
  /** The last frame's size, not the ceiling, set the wait before the request now out. */
  private holding = false;

  constructor(private readonly now: () => number) {
    this.changed = now();
  }

  /** The quality to ask the next frame at. */
  next(): number {
    const t = this.now();
    this.forget(t);
    if (this.level > 0 && t - this.changed >= STEP_UP_AFTER_MS) {
      const spent = this.frames.reduce((sum, f) => sum + f.bytes, 0);
      const held = this.frames.some((f) => f.paced);
      if (!held && spent < (FRAME_BUDGET * STEP_UP_AFTER_MS) / 1000 / 2) this.step(-1, t);
    }
    return FRAME_QUALITIES[this.level];
  }

  /**
   * A new frame of `bytes` was shown, `elapsed` ms after it was asked for, of
   * which `transfer` went on its bytes: how long after asking for it to ask
   * for the next.
   */
  frame(bytes: number, elapsed = 0, transfer = 0): number {
    const t = this.now();
    const wait = Math.max(FRAME_INTERVAL_MS, (bytes / FRAME_BUDGET) * 1000);
    this.frames.push({ at: t, bytes, paced: this.holding });
    // What a smaller frame would shorten, the budget's wait or the transfer,
    // against what it would not: the ceiling and the rest of the request.
    const fixed = Math.max(0, elapsed - transfer);
    this.holding = Math.max(wait, transfer) > Math.max(FRAME_INTERVAL_MS, fixed);
    this.forget(t);
    if (this.level < FRAME_QUALITIES.length - 1 && t - this.changed >= STEP_DOWN_AFTER_MS) {
      const window = this.frames.filter((f) => t - f.at < STEP_DOWN_AFTER_MS);
      if (window.filter((f) => f.paced).length * 2 > window.length) this.step(1, t);
    }
    return wait;
  }

  /** An answer with nothing new: whatever the wait before it was, it held nothing back. */
  unchanged(): void {
    this.holding = false;
  }

  private step(by: number, t: number): void {
    this.level += by;
    this.changed = t;
  }

  private forget(t: number): void {
    this.frames = this.frames.filter((f) => t - f.at < STEP_UP_AFTER_MS);
  }
}

function sleep(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    if (signal.aborted) return resolve();
    const done = () => {
      clearTimeout(timer);
      signal.removeEventListener("abort", done);
      resolve();
    };
    const timer = setTimeout(done, ms);
    signal.addEventListener("abort", done);
  });
}

/**
 * JPEG frames, acknowledged: the next is asked for only once the last is
 * drawn, so a slow link gets fewer frames rather than a backlog.
 */
export class FrameLoop {
  private abort: AbortController | null = null;
  private etag = "";

  constructor(
    private readonly options: {
      fetch: (request: { since: string; quality: number }, signal: AbortSignal) => Promise<FrameResult>;
      /** False when there was nowhere to draw it. */
      draw: (frame: Frame) => Promise<boolean | void> | boolean | void;
      /**
       * After every answer but a frame there was nowhere to draw, which is
       * as if it never came; a thrown fetch or draw arrives as an error.
       */
      onResult?: (result: FrameResult) => void;
      now?: () => number;
      sleep?: (ms: number, signal: AbortSignal) => Promise<void>;
    },
  ) {
    this.pacer = new FramePacer(options.now ?? (() => performance.now()));
  }

  /** Kept across restarts: a new tab is on the same link. */
  private readonly pacer: FramePacer;

  get running(): boolean {
    return this.abort !== null;
  }

  start(): void {
    if (this.abort) return;
    const abort = new AbortController();
    this.abort = abort;
    void this.run(abort.signal);
  }

  stop(): void {
    this.abort?.abort();
    this.abort = null;
  }

  /** Something else is to be shown: drop the request in flight and start over. */
  restart(): void {
    this.etag = "";
    if (!this.abort) return;
    this.stop();
    this.start();
  }

  private async run(signal: AbortSignal): Promise<void> {
    const now = this.options.now ?? (() => performance.now());
    const wait = this.options.sleep ?? sleep;
    let errors = 0;
    while (!signal.aborted) {
      const started = now();
      let result: FrameResult;
      let pace = FRAME_INTERVAL_MS;
      try {
        result = await this.options.fetch({ since: this.etag, quality: this.pacer.next() }, signal);
        if (signal.aborted) return;
        if (result.kind === "frame") {
          const drawn = await this.options.draw(result);
          if (signal.aborted) return;
          // Not shown, so not to be skipped as unchanged next time.
          if (drawn === false) {
            await wait(UNCHANGED_DELAY_MS, signal);
            continue;
          }
          this.etag = result.etag;
          pace = this.pacer.frame(result.image.size, now() - started, result.transferMs ?? 0);
        }
      } catch (error) {
        if (signal.aborted) return;
        result = { kind: "error", message: error instanceof Error ? error.message : String(error) };
      }
      this.options.onResult?.(result);
      if (result.kind !== "frame") this.pacer.unchanged();
      let delay: number;
      switch (result.kind) {
        case "frame":
          errors = 0;
          delay = Math.max(0, pace - (now() - started));
          break;
        case "unchanged":
          errors = 0;
          delay = UNCHANGED_DELAY_MS;
          break;
        case "not-running":
          delay = NOT_RUNNING_DELAY_MS;
          break;
        case "error":
          delay = frameBackoff(errors++);
          break;
      }
      await wait(delay, signal);
    }
  }
}

/** Ask for a frame of the browser's page from `GET /api/browser/frame`. */
export async function fetchFrame(
  params: { conversation: string; agent: string; tab: string; quality: number; since: string },
  signal: AbortSignal,
): Promise<FrameResult> {
  const query = new URLSearchParams({
    conversation: params.conversation,
    agent: params.agent,
    tab: params.tab,
    quality: String(params.quality),
    since: params.since,
  });
  const response = await fetch(`/api/browser/frame?${query}`, {
    credentials: "same-origin",
    cache: "no-store",
    signal,
  });
  if (response.status === 200) {
    // fetch resolves with the headers, the body comes after: its time is
    // what a smaller frame would save.
    const headers = performance.now();
    const image = await response.blob();
    return {
      kind: "frame",
      image,
      etag: response.headers.get("etag") ?? "",
      width: Number(response.headers.get("x-bruh-frame-width")) || 0,
      height: Number(response.headers.get("x-bruh-frame-height")) || 0,
      transferMs: performance.now() - headers,
    };
  }
  if (response.status === 204) return { kind: "unchanged" };
  if (response.status === 409) return { kind: "not-running" };
  if (response.status === 401) authenticationExpired.dispatchEvent(new Event("expired"));
  const text = await response.text().catch(() => "");
  return { kind: "error", message: text.trim() || `Frame request failed (${response.status})` };
}

/** The tab to show: the one picked when it still exists, else the agent's. */
export function shownTab(
  tabs: { id: string }[],
  activeTab: string,
  picked: string | null,
): string {
  if (picked && tabs.some((t) => t.id === picked)) return picked;
  if (tabs.some((t) => t.id === activeTab)) return activeTab;
  return tabs[0]?.id ?? activeTab;
}

/** How a tab is labelled: its title, else where it is. */
export function tabLabel(tab: { title: string; url: string }): string {
  if (tab.title.trim()) return tab.title.trim();
  if (!tab.url || tab.url === "about:blank") return "New tab";
  try {
    const url = new URL(tab.url);
    return url.host || tab.url;
  } catch {
    return tab.url;
  }
}

export type Zoom = { scale: number; x: number; y: number };
export const NO_ZOOM: Zoom = { scale: 1, x: 0, y: 0 };

/**
 * The pinch zoom that keeps the content under the fingers under them. `start`
 * is the zoom when the pinch began; distances and midpoints are relative to
 * the stage's unzoomed box, whose size is `stage`.
 */
export function pinchZoom(
  start: Zoom,
  startMid: Point,
  startDistance: number,
  mid: Point,
  distance: number,
  stage: Size,
): Zoom {
  const scale = clamp(start.scale * (startDistance > 0 ? distance / startDistance : 1), 1, 4);
  // The stage point that was under the fingers.
  const px = (startMid.x - start.x) / start.scale;
  const py = (startMid.y - start.y) / start.scale;
  return clampZoom({ scale, x: mid.x - px * scale, y: mid.y - py * scale }, stage);
}

/** Keep zoomed content covering the stage: no gaps at its edges. */
export function clampZoom(zoom: Zoom, stage: Size): Zoom {
  const scale = clamp(zoom.scale, 1, 4);
  if (scale <= 1.001) return NO_ZOOM;
  return {
    scale,
    x: clamp(zoom.x, stage.width - stage.width * scale, 0),
    y: clamp(zoom.y, stage.height - stage.height * scale, 0),
  };
}

export const PANE_MIN_WIDTH = 320;
export const PANE_DEFAULT_WIDTH = 560;
/** Room the conversation keeps beside the pane. */
export const CONVERSATION_MIN_WIDTH = 380;

/** The pane's width: as the human left it, within what the window allows. */
export function paneWidth(wanted: number, windowWidth: number, sidebarWidth: number): { width: number; max: number } {
  const max = Math.max(PANE_MIN_WIDTH, windowWidth - sidebarWidth - CONVERSATION_MIN_WIDTH);
  const width = Number.isFinite(wanted) && wanted > 0 ? wanted : PANE_DEFAULT_WIDTH;
  return { width: Math.round(clamp(width, PANE_MIN_WIDTH, max)), max };
}
