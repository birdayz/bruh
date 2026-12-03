import { afterEach, describe, expect, it, vi } from "vitest";
import { authenticationExpired } from "./auth";
import { BrowserKey_Type, BrowserPointer_Type } from "@/gen/bruh/web/v1/web_pb";
import {
  clampZoom,
  coalesce,
  containRect,
  fetchFrame,
  FRAME_BUDGET,
  FRAME_INTERVAL_MS,
  FRAME_QUALITIES,
  frameBackoff,
  FrameLoop,
  FramePacer,
  InputQueue,
  KeyTracker,
  MAX_BATCH,
  NO_ZOOM,
  NOT_RUNNING_DELAY_MS,
  pageScale,
  paneWidth,
  PANE_DEFAULT_WIDTH,
  PANE_MIN_WIDTH,
  pinchZoom,
  shownTab,
  splitText,
  STEP_DOWN_AFTER_MS,
  STEP_UP_AFTER_MS,
  tabLabel,
  TEXT_CHUNK_BYTES,
  textEdit,
  utf8Length,
  toViewport,
  UNCHANGED_DELAY_MS,
  wheelPixels,
  type FrameResult,
  type InputEvent,
} from "./browser";

const move = (x: number, y: number): InputEvent => ({ case: "pointer", value: { type: BrowserPointer_Type.MOVE, x, y, button: 0 } });
const down = (x: number, y: number, button = 0): InputEvent => ({ case: "pointer", value: { type: BrowserPointer_Type.DOWN, x, y, button } });
const up = (x: number, y: number, button = 0): InputEvent => ({ case: "pointer", value: { type: BrowserPointer_Type.UP, x, y, button } });
const keyDown = (key: string): InputEvent => ({ case: "key", value: { type: BrowserKey_Type.DOWN, key } });
const keyUp = (key: string): InputEvent => ({ case: "key", value: { type: BrowserKey_Type.UP, key } });
const text = (value: string): InputEvent => ({ case: "text", value });
const wheel = (x: number, y: number, deltaX: number, deltaY: number): InputEvent => ({ case: "wheel", value: { x, y, deltaX, deltaY } });
const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

describe("coordinates", () => {
  const viewport = { width: 1280, height: 800 };

  it("letterboxes wide content in a tall box and pillarboxes tall content in a wide one", () => {
    expect(containRect({ left: 0, top: 0, width: 640, height: 800 }, viewport)).toEqual({ left: 0, top: 200, width: 640, height: 400 });
    expect(containRect({ left: 10, top: 20, width: 1000, height: 400 }, viewport)).toEqual({ left: 190, top: 20, width: 640, height: 400 });
    // Nothing to fit: the box itself.
    expect(containRect({ left: 1, top: 2, width: 3, height: 4 }, { width: 0, height: 0 })).toEqual({ left: 1, top: 2, width: 3, height: 4 });
  });

  it("maps client points through the letterbox to page pixels", () => {
    const box = { left: 100, top: 50, width: 640, height: 800 };
    // Content is 640x400 at top 250.
    expect(toViewport({ x: 100, y: 250 }, box, viewport, viewport)).toEqual({ x: 0, y: 0, inside: true });
    expect(toViewport({ x: 420, y: 450 }, box, viewport, viewport)).toEqual({ x: 640, y: 400, inside: true });
    const corner = toViewport({ x: 740, y: 650 }, box, viewport, viewport);
    expect(corner).toEqual({ x: 1279, y: 799, inside: true });
  });

  it("clamps points in the letterbox to the page's edge and says they missed", () => {
    const box = { left: 0, top: 0, width: 640, height: 800 };
    expect(toViewport({ x: 320, y: 10 }, box, viewport, viewport)).toEqual({ x: 640, y: 0, inside: false });
    expect(toViewport({ x: -50, y: 790 }, box, viewport, viewport)).toEqual({ x: 0, y: 799, inside: false });
  });

  it("uses the media's own size for the letterbox when it differs from the viewport's", () => {
    // Frames at twice the pixel density draw the same page.
    const box = { left: 0, top: 0, width: 640, height: 800 };
    expect(toViewport({ x: 320, y: 400 }, box, { width: 2560, height: 1600 }, viewport)).toEqual({ x: 640, y: 400, inside: true });
    // Unknown media size: the viewport's shape.
    expect(toViewport({ x: 320, y: 400 }, box, { width: 0, height: 0 }, viewport)).toEqual({ x: 640, y: 400, inside: true });
  });

  it("follows a zoomed media box", () => {
    // Zoomed 2x and panned: the element's box is twice the size, offset.
    const box = { left: -320, top: -200, width: 1280, height: 800 };
    expect(toViewport({ x: 0, y: 0 }, box, viewport, viewport)).toEqual({ x: 320, y: 200, inside: true });
    expect(pageScale(box, viewport, viewport)).toBe(1);
    expect(pageScale({ left: 0, top: 0, width: 640, height: 400 }, viewport, viewport)).toBe(2);
  });
});

describe("wheel", () => {
  it("turns lines and pages into pixels", () => {
    const page = { width: 1000, height: 800 };
    expect(wheelPixels({ deltaX: 3, deltaY: -7, deltaMode: 0 }, page)).toEqual({ deltaX: 3, deltaY: -7 });
    expect(wheelPixels({ deltaX: 0, deltaY: 3, deltaMode: 1 }, page)).toEqual({ deltaX: 0, deltaY: 120 });
    expect(wheelPixels({ deltaX: 1, deltaY: -1, deltaMode: 2 }, page)).toEqual({ deltaX: 900, deltaY: -720 });
  });
});

describe("keys", () => {
  const key = (k: string, more: Partial<Parameters<KeyTracker["down"]>[0]> = {}) => ({ key: k, code: `Key${k.toUpperCase()}`, ...more });

  it("types printable keys as text, shifted or not, spaces included", () => {
    const keys = new KeyTracker(false);
    expect(keys.down(key("a"))).toEqual({ events: [text("a")], handled: true });
    expect(keys.down(key("A", { shiftKey: true }))).toEqual({ events: [text("A")], handled: true });
    expect(keys.down({ key: " ", code: "Space" })).toEqual({ events: [text(" ")], handled: true });
    expect(keys.down({ key: "é", code: "KeyE" }).events).toEqual([text("é")]);
    expect(keys.down({ key: "😀", code: "" }).events).toEqual([text("😀")]);
    // Nothing was pressed in the browser, so nothing comes up.
    expect(keys.up(key("a"))).toEqual({ events: [], handled: false });
  });

  it("holds named keys from down until up, by physical key", () => {
    const keys = new KeyTracker(false);
    expect(keys.down({ key: "Enter", code: "Enter" })).toEqual({ events: [keyDown("Enter")], handled: true });
    expect(keys.down({ key: "Tab", code: "Tab" }).handled).toBe(true);
    expect(keys.up({ key: "Enter", code: "Enter" })).toEqual({ events: [keyUp("Enter")], handled: true });
    expect(keys.release()).toEqual([keyUp("Tab")]);
    expect(keys.release()).toEqual([]);
  });

  it("forwards modifiers once while held, then the up", () => {
    const keys = new KeyTracker(false);
    expect(keys.down({ key: "Shift", code: "ShiftLeft" }).events).toEqual([keyDown("Shift")]);
    expect(keys.down({ key: "Shift", code: "ShiftLeft", repeat: true, shiftKey: true }).events).toEqual([]);
    expect(keys.down({ key: "ArrowLeft", code: "ArrowLeft", shiftKey: true }).events).toEqual([keyDown("ArrowLeft")]);
    expect(keys.up({ key: "Shift", code: "ShiftLeft" }).events).toEqual([keyUp("Shift")]);
    expect(keys.release()).toEqual([keyUp("ArrowLeft")]);
  });

  it("presses shortcuts whole, since macOS never reports their key coming up", () => {
    const keys = new KeyTracker(false);
    expect(keys.down({ key: "Control", code: "ControlLeft" }).events).toEqual([keyDown("Control")]);
    expect(keys.down(key("a", { ctrlKey: true }))).toEqual({ events: [keyDown("a"), keyUp("a")], handled: true });
    expect(keys.down({ key: "Enter", code: "Enter", ctrlKey: true }).events).toEqual([keyDown("Enter"), keyUp("Enter")]);
    expect(keys.release()).toEqual([keyUp("Control")]);
  });

  it("maps a Mac's Command to Control and lets Option type characters", () => {
    const keys = new KeyTracker(true);
    expect(keys.down({ key: "Meta", code: "MetaLeft" }).events).toEqual([keyDown("Control")]);
    expect(keys.down(key("a", { metaKey: true })).events).toEqual([keyDown("a"), keyUp("a")]);
    expect(keys.up({ key: "Meta", code: "MetaLeft" }).events).toEqual([keyUp("Control")]);
    expect(keys.down({ key: "å", code: "KeyA", altKey: true }).events).toEqual([text("å")]);
    // Elsewhere Alt is a modifier for shortcuts.
    expect(new KeyTracker(false).down(key("a", { altKey: true })).events).toEqual([keyDown("Alt"), keyDown("a"), keyUp("a")]);
    expect(new KeyTracker(false).down({ key: "OS", code: "MetaLeft" }).events).toEqual([keyDown("Meta")]);
  });

  it("turns a Mac's Option word moves into Control's, with Alt up remotely", () => {
    const keys = new KeyTracker(true);
    expect(keys.down({ key: "Alt", code: "AltLeft", altKey: true }).events).toEqual([keyDown("Alt")]);
    for (const name of ["ArrowLeft", "ArrowRight", "Backspace", "Delete"])
      expect(keys.down({ key: name, code: name, altKey: true })).toEqual({
        events: [...(name === "ArrowLeft" ? [keyUp("Alt")] : []), keyDown("Control"), keyDown(name), keyUp(name), keyUp("Control")],
        handled: true,
      });
    // Selecting by word keeps Shift.
    keys.down({ key: "Shift", code: "ShiftLeft", altKey: true, shiftKey: true });
    expect(keys.down({ key: "ArrowLeft", code: "ArrowLeft", altKey: true, shiftKey: true }).events).toEqual([
      keyDown("Control"), keyDown("ArrowLeft"), keyUp("ArrowLeft"), keyUp("Control"),
    ]);
    // Nothing is left held but Shift.
    expect(keys.up({ key: "Alt", code: "AltLeft" }).events).toEqual([]);
    expect(keys.release()).toEqual([keyUp("Shift")]);
    // With Command or Control too, it is a chord, not a word move.
    const chord = new KeyTracker(true);
    chord.down({ key: "Meta", code: "MetaLeft", metaKey: true });
    chord.down({ key: "Alt", code: "AltLeft", metaKey: true, altKey: true });
    expect(chord.down({ key: "ArrowLeft", code: "ArrowLeft", metaKey: true, altKey: true }).events).toEqual([keyDown("ArrowLeft"), keyUp("ArrowLeft")]);
    expect(chord.release()).toEqual([keyUp("Control"), keyUp("Alt")]);
    expect(new KeyTracker(true).down({ key: "Backspace", code: "Backspace", ctrlKey: true, altKey: true }).events).toEqual([
      keyDown("Control"), keyDown("Alt"), keyDown("Backspace"), keyUp("Backspace"),
    ]);
    // Elsewhere Alt+Left is the user's own Back.
    expect(new KeyTracker(false).down({ key: "ArrowLeft", code: "ArrowLeft", altKey: true }).events).toEqual([
      keyDown("Alt"), keyDown("ArrowLeft"), keyUp("ArrowLeft"),
    ]);
  });

  it("turns a Mac's Command line moves into Home, End and their deletes, then Command is Control again", () => {
    const keys = new KeyTracker(true);
    const cmd = (k: string, more: Partial<Parameters<KeyTracker["down"]>[0]> = {}) => keys.down({ key: k, code: k, metaKey: true, ...more }).events;
    expect(keys.down({ key: "Meta", code: "MetaLeft", metaKey: true }).events).toEqual([keyDown("Control")]);
    // Control, which Command holds remotely, lets go for the move.
    expect(cmd("ArrowLeft")).toEqual([keyUp("Control"), keyDown("Home"), keyUp("Home")]);
    expect(cmd("ArrowRight")).toEqual([keyDown("End"), keyUp("End")]);
    expect(cmd("ArrowUp")).toEqual([keyDown("Control"), keyDown("Home"), keyUp("Home"), keyUp("Control")]);
    expect(cmd("ArrowDown")).toEqual([keyDown("Control"), keyDown("End"), keyUp("End"), keyUp("Control")]);
    // Deleting to the line's start or end: select to it, then delete.
    expect(cmd("Backspace")).toEqual([keyDown("Shift"), keyDown("Home"), keyUp("Home"), keyUp("Shift"), keyDown("Backspace"), keyUp("Backspace")]);
    expect(cmd("Delete")).toEqual([keyDown("Shift"), keyDown("End"), keyUp("End"), keyUp("Shift"), keyDown("Delete"), keyUp("Delete")]);
    // Other Command shortcuts are Control's, pressed again.
    expect(cmd("a")).toEqual([keyDown("Control"), keyDown("a"), keyUp("a")]);
    // Shift held selects to the line's end, and stays held.
    keys.down({ key: "Shift", code: "ShiftLeft", metaKey: true, shiftKey: true });
    expect(cmd("ArrowRight", { shiftKey: true })).toEqual([keyUp("Control"), keyDown("End"), keyUp("End")]);
    expect(cmd("Backspace", { shiftKey: true })).toEqual([keyDown("Home"), keyUp("Home"), keyDown("Backspace"), keyUp("Backspace")]);
    expect(keys.release()).toEqual([keyUp("Shift")]);
    // Elsewhere Meta is Meta, and Meta+Left a chord.
    expect(new KeyTracker(false).down({ key: "ArrowLeft", code: "ArrowLeft", metaKey: true }).events).toEqual([
      keyDown("Meta"), keyDown("ArrowLeft"), keyUp("ArrowLeft"),
    ]);
  });

  it("types AltGr characters, which Windows reports as Ctrl+Alt, with no modifier held remotely", () => {
    const keys = new KeyTracker(false);
    expect(keys.down({ key: "Control", code: "ControlLeft", ctrlKey: true }).events).toEqual([keyDown("Control")]);
    expect(keys.down({ key: "AltGraph", code: "AltRight", ctrlKey: true, altKey: true, altGraph: true }).events).toEqual([]);
    expect(keys.down({ key: "@", code: "KeyQ", ctrlKey: true, altKey: true, altGraph: true }).events).toEqual([keyUp("Control"), text("@")]);
    // Already up there: letting go here sends nothing.
    expect(keys.up({ key: "Control", code: "ControlLeft" }).events).toEqual([]);
  });

  it("presses a shortcut's modifiers again when typing let them go", () => {
    const keys = new KeyTracker(true);
    keys.down({ key: "Meta", code: "MetaLeft", metaKey: true });
    keys.down({ key: "Alt", code: "AltLeft", metaKey: true, altKey: true });
    // Option types a character: Control and Alt let go remotely.
    expect(keys.down({ key: "ø", code: "KeyO", altKey: true }).events).toEqual([keyUp("Control"), keyUp("Alt"), text("ø")]);
    expect(keys.down(key("z", { metaKey: true, shiftKey: true })).events).toEqual([keyDown("Control"), keyDown("z"), keyUp("z")]);
    expect(keys.up({ key: "Meta", code: "MetaLeft" }).events).toEqual([keyUp("Control")]);
  });

  it("leaves composition, dead keys and soft keyboards to the text field", () => {
    const keys = new KeyTracker(false);
    for (const e of [
      { key: "Process", code: "KeyA" },
      { key: "Dead", code: "Quote" },
      { key: "Unidentified", code: "" },
      { key: "a", code: "KeyA", isComposing: true },
      { key: "a", code: "KeyA", keyCode: 229 },
    ])
      expect(keys.down(e)).toEqual({ events: [], handled: false });
  });

  it("lets paste shortcuts reach the browser so the paste event carries the text", () => {
    const keys = new KeyTracker(false);
    keys.down({ key: "Control", code: "ControlLeft", ctrlKey: true });
    // The pasted text must not be typed with Control down.
    expect(keys.down(key("v", { ctrlKey: true }))).toEqual({ events: [keyUp("Control")], handled: false });
    expect(keys.release()).toEqual([]);
    expect(new KeyTracker(true).down(key("v", { metaKey: true }))).toEqual({ events: [], handled: false });
    expect(new KeyTracker(false).down({ key: "Insert", code: "Insert", shiftKey: true })).toEqual({ events: [], handled: false });
    // Ctrl+V on a Mac is not paste.
    expect(new KeyTracker(true).down(key("v", { ctrlKey: true })).events).toEqual([keyDown("Control"), keyDown("v"), keyUp("v")]);
  });

  it("swallows lock keys, whose effect is already in the characters", () => {
    expect(new KeyTracker(false).down({ key: "CapsLock", code: "CapsLock" })).toEqual({ events: [], handled: true });
  });

  it("releases a key by the one it was pressed as, even when shift changed it", () => {
    const keys = new KeyTracker(false);
    keys.down({ key: "Shift", code: "ShiftLeft" });
    expect(keys.down({ key: "PageDown", code: "PageDown", shiftKey: true }).events).toEqual([keyDown("PageDown")]);
    keys.up({ key: "Shift", code: "ShiftLeft" });
    expect(keys.up({ key: "PageDown", code: "PageDown" }).events).toEqual([keyUp("PageDown")]);
  });
});

describe("text edits", () => {
  const backspace = [keyDown("Backspace"), keyUp("Backspace")];
  const enter = [keyDown("Enter"), keyUp("Enter")];

  it("types what was appended and erases what was removed", () => {
    expect(textEdit("\u200b", "\u200bhello")).toEqual([text("hello")]);
    expect(textEdit("\u200b", "")).toEqual(backspace);
    expect(textEdit("\u200bhel", "\u200bhelp")).toEqual([text("p")]);
    expect(textEdit("\u200bhelo", "\u200bhelp")).toEqual([...backspace, text("p")]);
    expect(textEdit("\u200bteh", "\u200bthe ")).toEqual([...backspace, ...backspace, text("he ")]);
    expect(textEdit("same", "same")).toEqual([]);
  });

  it("turns line breaks into Enter", () => {
    expect(textEdit("", "a\nb\n")).toEqual([text("a"), ...enter, text("b"), ...enter]);
  });

  it("erases characters, not UTF-16 halves", () => {
    expect(textEdit("x😀", "x")).toEqual(backspace);
    expect(textEdit("😀", "😁")).toEqual([...backspace, text("😁")]);
  });
});

describe("input queue", () => {
  /** A queue whose requests are answered when the test says. */
  function queue() {
    const sent: { tab: string; events: InputEvent[] }[] = [];
    let release: (() => void) | null = null;
    const q = new InputQueue(
      (tab, events) => {
        sent.push({ tab, events });
        return new Promise<void>((resolve) => (release = resolve));
      },
      () => {},
    );
    const answer = async () => {
      const r = release;
      release = null;
      r?.();
      await flush();
    };
    return { q, sent, answer };
  }

  it("sends what was pushed together in one request, and keeps one in flight", async () => {
    const { q, sent, answer } = queue();
    q.push(move(1, 1), "t");
    q.push(down(1, 1), "t");
    q.push(up(1, 1), "t");
    await flush();
    expect(sent).toEqual([{ tab: "t", events: [move(1, 1), down(1, 1), up(1, 1)] }]);
    q.push(text("a"), "t");
    q.push(keyDown("Enter"), "t");
    await flush();
    expect(sent).toHaveLength(1);
    await answer();
    expect(sent[1]).toEqual({ tab: "t", events: [text("a"), keyDown("Enter")] });
    await answer();
    await q.idle();
    expect(q.pending).toBe(0);
  });

  it("coalesces queued moves to the latest without reordering downs and ups", async () => {
    const { q, sent, answer } = queue();
    q.push(text("x"), "t");
    await flush();
    q.push(move(1, 1), "t");
    q.push(move(2, 2), "t");
    q.push(down(2, 2), "t");
    q.push(move(3, 3), "t");
    q.push(move(4, 4), "t");
    q.push(up(4, 4), "t");
    q.push(move(5, 5), "t");
    await answer();
    expect(sent[1].events).toEqual([move(2, 2), down(2, 2), move(4, 4), up(4, 4), move(5, 5)]);
  });

  it("adds up queued wheel turns and joins queued typing", async () => {
    const { q, sent, answer } = queue();
    q.push(text("x"), "t");
    await flush();
    q.push(wheel(1, 1, 0, 10), "t");
    q.push(wheel(2, 2, 5, 20), "t");
    q.push(text("ab"), "t");
    q.push(text("c"), "t");
    await answer();
    expect(sent[1].events).toEqual([wheel(2, 2, 5, 30), text("abc")]);
  });

  it("never merges into a request already sent", async () => {
    const { q, sent, answer } = queue();
    q.push(move(1, 1), "t");
    await flush();
    q.push(move(2, 2), "t");
    await answer();
    expect(sent.map((s) => s.events)).toEqual([[move(1, 1)], [move(2, 2)]]);
  });

  it("splits batches where the tab changes, so input lands where it was aimed", async () => {
    const { q, sent, answer } = queue();
    q.push(text("a"), "one");
    q.push(text("b"), "one");
    q.push(text("c"), "two");
    await flush();
    expect(sent).toEqual([{ tab: "one", events: [text("ab")] }]);
    await answer();
    expect(sent[1]).toEqual({ tab: "two", events: [text("c")] });
  });

  it("reports a failure before taking the next batch, so clearing then drops what waited", async () => {
    const sent: InputEvent[][] = [];
    const order: string[] = [];
    let fail: (error: unknown) => void = () => {};
    const q: InputQueue = new InputQueue(
      (_tab, events) => {
        sent.push(events);
        order.push("send");
        return sent.length === 1 ? new Promise((_, reject) => (fail = reject)) : Promise.resolve();
      },
      () => {
        order.push("error");
        q.clear();
      },
    );
    q.push(text("a"), "t");
    await flush();
    // Queued behind the request that is about to be refused.
    q.push(move(1, 1), "t");
    q.push(keyDown("Enter"), "t");
    fail(new Error("no control"));
    await q.idle();
    expect(sent).toEqual([[text("a")]]);
    expect(order).toEqual(["send", "error"]);
    // Later input goes out as usual.
    q.push(move(2, 2), "t");
    await q.idle();
    expect(sent[1]).toEqual([move(2, 2)]);
  });

  it("keeps typed text in pieces the server accepts, however it arrives", async () => {
    const { q, sent, answer } = queue();
    q.push(move(0, 0), "t");
    await flush();
    // Two 10 KiB pastes queued behind a request: too big to be one event.
    q.push(text("a".repeat(10 * 1024)), "t");
    q.push(text("b".repeat(10 * 1024)), "t");
    q.push(text("c"), "t");
    await answer();
    expect(sent[1].events.map((e) => (e.case === "text" ? e.value.length : e.case))).toEqual([10 * 1024, 10 * 1024 + 1]);
    // One paste far over the limit, of characters wider than a byte.
    const paste = "é".repeat(20 * 1024);
    q.push(text(paste), "t");
    await answer();
    const pieces = sent[2].events.map((e) => (e.case === "text" ? e.value : ""));
    expect(pieces.join("")).toBe(paste);
    // 40 KiB of two-byte characters.
    expect(pieces.map(utf8Length)).toEqual([TEXT_CHUNK_BYTES, TEXT_CHUNK_BYTES, 40 * 1024 - 2 * TEXT_CHUNK_BYTES]);
    await answer();
  });

  it("sends at most MAX_BATCH events a request, the rest in the next", async () => {
    const { q, sent, answer } = queue();
    for (let i = 0; i < MAX_BATCH + 5; i++) q.push(i % 2 ? keyUp("a") : keyDown("a"), "t");
    await flush();
    expect(sent[0].events).toHaveLength(MAX_BATCH);
    await answer();
    expect(sent[1].events).toHaveLength(5);
    // In order: event MAX_BATCH (even) leads the second request.
    expect(sent[1].events[0]).toEqual(keyDown("a"));
    expect(sent[0].events.at(-1)).toEqual(keyUp("a"));
    expect(MAX_BATCH).toBeLessThanOrEqual(512);
  });
});

describe("text pieces", () => {
  it("splits by UTF-8 bytes without cutting a character", () => {
    expect(splitText("abcdef", 4)).toEqual(["abcd", "ef"]);
    // é is two bytes, 😀 four.
    expect(splitText("aéé", 4)).toEqual(["aé", "é"]);
    expect(splitText("a😀b", 4)).toEqual(["a", "😀", "b"]);
    expect(splitText("", 4)).toEqual([]);
    expect(utf8Length("aé😀")).toBe(7);
  });

  it("joins typing only while the result fits", () => {
    const big = "x".repeat(TEXT_CHUNK_BYTES - 1);
    expect(coalesce(text(big), text("y"))).toEqual(text(`${big}y`));
    expect(coalesce(text(big), text("yz"))).toBeNull();
    expect(coalesce(text(big), text("é"))).toBeNull();
  });
});

describe("frame loop", () => {
  afterEach(() => vi.unstubAllGlobals());

  function loop(results: (FrameResult | Error)[]) {
    const delays: number[] = [];
    const sinces: string[] = [];
    const drawn: string[] = [];
    const seen: FrameResult["kind"][] = [];
    let t = 0;
    let stop: () => void = () => {};
    const frames = new FrameLoop({
      fetch: async ({ since }) => {
        sinces.push(since);
        const next = results.shift();
        if (!next) {
          stop();
          return { kind: "unchanged" };
        }
        if (next instanceof Error) throw next;
        return next;
      },
      draw: (frame) => {
        t += 10;
        drawn.push(frame.etag);
      },
      onResult: (result) => seen.push(result.kind),
      now: () => t,
      sleep: async (ms) => {
        delays.push(ms);
      },
    });
    stop = () => frames.stop();
    return { frames, delays, sinces, drawn, seen };
  }
  const frame = (etag: string): FrameResult => ({ kind: "frame", image: new Blob(), etag, width: 2, height: 1 });

  it("asks again only after drawing, passing back the last frame's tag, at most ~30 a second", async () => {
    const l = loop([frame("a"), { kind: "unchanged" }, frame("b")]);
    l.frames.start();
    await flush();
    expect(l.drawn).toEqual(["a", "b"]);
    expect(l.sinces).toEqual(["", "a", "a", "b"]);
    expect(l.delays.slice(0, 3)).toEqual([FRAME_INTERVAL_MS - 10, UNCHANGED_DELAY_MS, FRAME_INTERVAL_MS - 10]);
    expect(l.frames.running).toBe(false);
  });

  it("backs off on errors from 250ms to 2s and resets on success", async () => {
    const l = loop([new Error("down"), { kind: "error", message: "500" }, new Error("x"), new Error("x"), new Error("x"), frame("a"), new Error("x")]);
    l.frames.start();
    await flush();
    expect(l.delays).toEqual([250, 500, 1000, 2000, 2000, FRAME_INTERVAL_MS - 10, 250]);
    expect(l.seen.slice(0, 2)).toEqual(["error", "error"]);
    expect(frameBackoff(10)).toBe(2000);
  });

  it("asks at the pacer's quality and waits as long as the budget needs after a big frame", async () => {
    const asked: { since: string; quality: number }[] = [];
    const delays: number[] = [];
    let t = 0;
    const frames: FrameLoop = new FrameLoop({
      fetch: async (request) => {
        asked.push(request);
        if (asked.length === 3) frames.stop();
        t += 20;
        return asked.length === 1
          ? { kind: "frame", image: new Blob([new Uint8Array(100 * 1024)]), etag: "big", width: 2, height: 1 }
          : { kind: "unchanged" };
      },
      draw: () => {},
      now: () => t,
      sleep: async (ms) => {
        delays.push(ms);
        t += ms;
      },
    });
    frames.start();
    await flush();
    expect(asked).toEqual([
      { since: "", quality: 80 },
      { since: "big", quality: 80 },
      { since: "big", quality: 80 },
    ]);
    // 100 KB at 400 KB/s: 250 ms from asking, 20 of them spent fetching.
    expect(delays).toEqual([(100 * 1024 * 1000) / FRAME_BUDGET - 20, UNCHANGED_DELAY_MS]);
  });

  it("asks at the lower quality its pacer steps down to on an animated page", async () => {
    const asked: number[] = [];
    let t = 0;
    const frames: FrameLoop = new FrameLoop({
      fetch: async ({ quality }) => {
        asked.push(quality);
        if (asked.length === 40) frames.stop();
        return { kind: "frame", image: new Blob([new Uint8Array(90 * 1024)]), etag: `f${asked.length}`, width: 2, height: 1 };
      },
      draw: () => {},
      now: () => t,
      sleep: async (ms) => {
        t += ms;
      },
    });
    frames.start();
    await flush();
    expect(asked).toHaveLength(40);
    expect([...new Set(asked)]).toEqual([80, 65, 50]);
  });

  it("keeps a page that changes now and then at the best quality, its unchanged answers telling the pacer nothing waited", async () => {
    const asked: number[] = [];
    let t = 0;
    const frames: FrameLoop = new FrameLoop({
      fetch: async ({ since, quality }) => {
        asked.push(quality);
        if (t > 20_000) frames.stop();
        // Changes every 1.5 s; the tag is the JPEG's, quality and all.
        const tag = `${Math.floor(t / 1500)}@${quality}`;
        if (tag === since) return { kind: "unchanged" };
        return { kind: "frame", image: new Blob([new Uint8Array(90 * 1024)]), etag: tag, width: 2, height: 1 };
      },
      draw: () => {},
      now: () => t,
      sleep: async (ms) => {
        t += ms;
      },
    });
    frames.start();
    await flush();
    expect(asked.length).toBeGreaterThan(100);
    expect(new Set(asked)).toEqual(new Set([80]));
  });

  it("tells its pacer how long each request took, so a slow link is not taken for the budget", async () => {
    const asked: number[] = [];
    let t = 0;
    const frames: FrameLoop = new FrameLoop({
      fetch: async ({ quality }) => {
        asked.push(quality);
        if (t > 10_000) frames.stop();
        // The link: 100 ms to answer. Every answer new, 30 KB.
        t += 100;
        return { kind: "frame", image: new Blob([new Uint8Array(30 * 1024)]), etag: `f${asked.length}`, width: 2, height: 1 };
      },
      draw: () => {},
      now: () => t,
      sleep: async (ms) => {
        t += ms;
      },
    });
    frames.start();
    await flush();
    expect(asked.length).toBeGreaterThan(90);
    expect(new Set(asked)).toEqual(new Set([80]));
  });

  it("tells its pacer how much of each request its bytes took, so a slow link's throughput steps quality down", async () => {
    const asked: number[] = [];
    let t = 0;
    const frames: FrameLoop = new FrameLoop({
      fetch: async ({ quality }) => {
        asked.push(quality);
        if (t > 10_000) frames.stop();
        // 20 ms away, 300 KB/s: 90 KB takes 300 ms to come.
        const transferMs = (90 * 1000) / 300;
        t += 20 + transferMs;
        return { kind: "frame", image: new Blob([new Uint8Array(90 * 1024)]), etag: `f${asked.length}`, width: 2, height: 1, transferMs };
      },
      draw: () => {},
      now: () => t,
      sleep: async (ms) => {
        t += ms;
      },
    });
    frames.start();
    await flush();
    expect([...new Set(asked)]).toEqual([80, 65, 50]);
  });

  it("waits longer while the browser is not running", async () => {
    const l = loop([{ kind: "not-running" }]);
    l.frames.start();
    await flush();
    expect(l.delays[0]).toBe(NOT_RUNNING_DELAY_MS);
  });

  it("waits for a slow draw before asking again, and drops it when restarted meanwhile", async () => {
    const sinces: string[] = [];
    const seen: string[] = [];
    const draws: { etag: string; done: (drawn?: boolean) => void }[] = [];
    const frames = new FrameLoop({
      fetch: async ({ since }) => {
        sinces.push(since);
        return frame(`f${sinces.length}`);
      },
      draw: (f) => new Promise<boolean | void>((resolve) => draws.push({ etag: f.etag, done: resolve })),
      onResult: (result) => seen.push(result.kind === "frame" ? result.etag : result.kind),
      sleep: async () => {},
    });
    frames.start();
    await flush();
    expect(sinces).toEqual([""]);
    expect(draws.map((d) => d.etag)).toEqual(["f1"]);
    await flush();
    // Not drawn yet: nothing more is asked for.
    expect(sinces).toEqual([""]);
    draws[0].done();
    await flush();
    expect(sinces).toEqual(["", "f1"]);
    // Restarted while f2 is being drawn: its tag is not kept, nor is it
    // reported, once that draw finishes.
    frames.restart();
    expect(sinces).toEqual(["", "f1", ""]);
    draws[1].done();
    await flush();
    // The new run's frame goes nowhere, so it asks with the tag it has.
    draws[2].done(false);
    await flush();
    expect(sinces).toEqual(["", "f1", "", ""]);
    expect(seen).toEqual(["f1"]);
    frames.stop();
  });

  it("keeps no tag for a frame there was nowhere to draw", async () => {
    const sinces: string[] = [];
    const seen: string[] = [];
    const delays: number[] = [];
    const frames = new FrameLoop({
      fetch: async ({ since }) => {
        sinces.push(since);
        if (sinces.length === 3) frames.stop();
        return frame(`f${sinces.length}`);
      },
      draw: (f) => f.etag !== "f1",
      onResult: (result) => seen.push(result.kind),
      sleep: async (ms) => {
        delays.push(ms);
      },
    });
    frames.start();
    await flush();
    // f1 was not shown, so the next request asks for a whole frame again.
    expect(sinces).toEqual(["", "", "f2"]);
    expect(seen).toEqual(["frame"]);
    expect(delays[0]).toBe(UNCHANGED_DELAY_MS);
  });

  it("starts over without a tag when restarted, dropping the request in flight", async () => {
    let resolveFirst: (r: FrameResult) => void = () => {};
    const sinces: string[] = [];
    const signals: AbortSignal[] = [];
    const drawn: string[] = [];
    const frames = new FrameLoop({
      fetch: ({ since }, signal) => {
        sinces.push(since);
        signals.push(signal);
        if (sinces.length === 1) return Promise.resolve(frame("a"));
        if (sinces.length === 2) return new Promise((resolve) => (resolveFirst = resolve));
        return new Promise(() => {});
      },
      draw: (f) => {
        drawn.push(f.etag);
      },
      sleep: async () => {},
    });
    frames.start();
    await flush();
    expect(sinces).toEqual(["", "a"]);
    frames.restart();
    expect(signals[1].aborted).toBe(true);
    resolveFirst(frame("stale"));
    await flush();
    expect(drawn).toEqual(["a"]);
    expect(sinces).toEqual(["", "a", ""]);
    frames.stop();
    expect(signals[2].aborted).toBe(true);
  });

  it("reads frames, unchanged, not running and errors from the frame endpoint", async () => {
    const fetch = vi.fn<typeof globalThis.fetch>();
    vi.stubGlobal("fetch", fetch);
    const params = { conversation: "c 1", agent: "root", tab: "t1", quality: 70, since: "\"e1\"" };
    const signal = new AbortController().signal;
    fetch.mockResolvedValueOnce(new Response(new Blob(["jpg"]), { status: 200, headers: { etag: "\"e2\"", "x-bruh-frame-width": "1280", "x-bruh-frame-height": "800" } }));
    const result = await fetchFrame(params, signal);
    expect(result).toMatchObject({ kind: "frame", etag: "\"e2\"", width: 1280, height: 800 });
    // How long its body took after the headers.
    expect(result.kind === "frame" && result.transferMs).toBeGreaterThanOrEqual(0);
    const [url, init] = fetch.mock.calls[0];
    expect(url).toBe("/api/browser/frame?conversation=c+1&agent=root&tab=t1&quality=70&since=%22e1%22");
    expect(init).toMatchObject({ credentials: "same-origin", signal });
    fetch.mockResolvedValueOnce(new Response(null, { status: 204 }));
    expect(await fetchFrame(params, signal)).toEqual({ kind: "unchanged" });
    fetch.mockResolvedValueOnce(new Response("", { status: 409 }));
    expect(await fetchFrame(params, signal)).toEqual({ kind: "not-running" });
    fetch.mockResolvedValueOnce(new Response("no such browser", { status: 404 }));
    expect(await fetchFrame(params, signal)).toEqual({ kind: "error", message: "no such browser" });
    // A running browser that could not be photographed: an error, not "not running".
    fetch.mockResolvedValueOnce(new Response("capturing the tab timed out", { status: 502 }));
    expect(await fetchFrame(params, signal)).toEqual({ kind: "error", message: "capturing the tab timed out" });
    fetch.mockResolvedValueOnce(new Response("", { status: 500 }));
    expect(await fetchFrame(params, signal)).toEqual({ kind: "error", message: "Frame request failed (500)" });
  });

  it("says the session expired when the frame endpoint refuses it", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response("sign in", { status: 401 })));
    const expired = vi.fn();
    authenticationExpired.addEventListener("expired", expired);
    try {
      const result = await fetchFrame({ conversation: "c", agent: "root", tab: "", quality: 70, since: "" }, new AbortController().signal);
      expect(result).toEqual({ kind: "error", message: "sign in" });
      expect(expired).toHaveBeenCalledOnce();
    } finally {
      authenticationExpired.removeEventListener("expired", expired);
    }
  });
});

describe("frame pacing", () => {
  const KB = 1024;
  function clock() {
    let t = 0;
    const pacer = new FramePacer(() => t);
    return { pacer, advance: (ms: number) => (t += ms), now: () => t };
  }
  /** An animated page: every request a new frame, of a size set by quality. */
  function animate(c: ReturnType<typeof clock>, ms: number, size: (quality: number) => number) {
    const shown: { at: number; quality: number; bytes: number }[] = [];
    const end = c.now() + ms;
    while (c.now() < end) {
      const quality = c.pacer.next();
      const bytes = size(quality);
      shown.push({ at: c.now(), quality, bytes });
      c.advance(c.pacer.frame(bytes));
    }
    return shown;
  }
  const sizes: Record<number, number> = { 80: 90 * KB, 65: 64 * KB, 50: 45 * KB };
  /** The most bytes any one second of `shown` spent. */
  const busiest = (shown: { at: number; bytes: number }[]) =>
    Math.max(...shown.map((s) => shown.filter((o) => o.at >= s.at && o.at < s.at + 1000).reduce((n, o) => n + o.bytes, 0)));

  it("asks at the best quality and lets small frames come 30 a second", () => {
    const c = clock();
    expect(c.pacer.next()).toBe(FRAME_QUALITIES[0]);
    expect(FRAME_QUALITIES).toEqual([80, 65, 50]);
    expect(c.pacer.frame(5 * KB)).toBe(FRAME_INTERVAL_MS);
    // Never paced by the budget, so never made smaller.
    const shown = animate(c, 10_000, () => 10 * KB);
    expect(new Set(shown.map((s) => s.quality))).toEqual(new Set([80]));
    expect(shown.length).toBeGreaterThanOrEqual(300);
  });

  it("waits for the budget to pay for a big frame", () => {
    expect(clock().pacer.frame(100 * KB)).toBe((100 * KB * 1000) / FRAME_BUDGET);
    expect(FRAME_BUDGET).toBe(400 * KB);
  });

  /** When the step from `quality` was decided: on the last frame shown at it. */
  const stepFrom = (shown: { at: number; quality: number }[], quality: number) =>
    shown.filter((s) => s.quality === quality).map((s) => s.at);

  it("steps quality down a second at a time before settling for fewer frames, within the budget throughout", () => {
    const c = clock();
    const shown = animate(c, 10_000, (q) => sizes[q]);
    expect([...new Set(shown.map((s) => s.quality))]).toEqual([80, 65, 50]);
    // Each step is decided on the first frame a full second into a quality.
    const at80 = stepFrom(shown, 80);
    const at65 = stepFrom(shown, 65);
    expect(at80.at(-1)!).toBeGreaterThanOrEqual(STEP_DOWN_AFTER_MS);
    expect(at80.at(-2)!).toBeLessThan(STEP_DOWN_AFTER_MS);
    expect(at65.at(-1)! - at80.at(-1)!).toBeGreaterThanOrEqual(STEP_DOWN_AFTER_MS);
    expect(at65.at(-2)! - at80.at(-1)!).toBeLessThan(STEP_DOWN_AFTER_MS);
    // At the lowest it stays, the budget pacing it: 45 KB frames, ~9 a second.
    expect(shown.filter((s) => s.at >= 4000).every((s) => s.quality === 50)).toBe(true);
    const lastSecond = shown.filter((s) => s.at >= 9000);
    expect(lastSecond.length).toBe(Math.ceil(FRAME_BUDGET / (45 * KB)));
    // Any second holds at most one frame more than the budget pays for, and
    // over a while the budget holds.
    expect(busiest(shown)).toBeLessThanOrEqual(FRAME_BUDGET + sizes[80]);
    // Each frame pays for the time until the next.
    const late = shown.filter((s) => s.at >= 5000);
    const spent = late.slice(0, -1).reduce((n, s) => n + s.bytes, 0);
    expect(spent / ((late.at(-1)!.at - late[0].at) / 1000)).toBeLessThanOrEqual(FRAME_BUDGET);
  });

  /** The page is still: only unchanged answers, every 60 ms, until `until`. */
  function still(c: ReturnType<typeof clock>, until: number) {
    const asked: { at: number; quality: number }[] = [];
    while (c.now() < until) {
      asked.push({ at: c.now(), quality: c.pacer.next() });
      c.pacer.unchanged();
      c.advance(UNCHANGED_DELAY_MS);
    }
    return asked;
  }

  /**
   * A page that changes every `every` ms, served as the frame endpoint does:
   * its tag is the JPEG's, so a new quality is a new frame of the same page.
   */
  function page(
    c: ReturnType<typeof clock>,
    ms: number,
    every: number,
    /**
     * The link: a round trip of `latency` ms for any answer, and for a frame
     * its bytes at `throughput` bytes a second on top.
     */
    link: { latency: number; throughput?: number } = { latency: 0 },
    size: Record<number, number> = sizes,
  ) {
    const shown: { at: number; quality: number; bytes: number }[] = [];
    const end = c.now() + ms;
    let since = "";
    while (c.now() < end) {
      const quality = c.pacer.next();
      const tag = `${Math.floor(c.now() / every)}@${quality}`;
      c.advance(link.latency);
      if (tag === since) {
        c.pacer.unchanged();
        c.advance(UNCHANGED_DELAY_MS);
        continue;
      }
      since = tag;
      const bytes = size[quality];
      const transfer = link.throughput ? (bytes / link.throughput) * 1000 : 0;
      c.advance(transfer);
      shown.push({ at: c.now(), quality, bytes });
      // As the loop does: the wait counts from asking.
      const elapsed = link.latency + transfer;
      c.advance(Math.max(0, c.pacer.frame(bytes, elapsed, transfer) - elapsed));
    }
    return shown;
  }
  /** Frames a second shown at `quality`. */
  const rate = (shown: { at: number; quality: number }[], quality: number) => {
    const at = shown.filter((s) => s.quality === quality).map((s) => s.at);
    return ((at.length - 1) * 1000) / (at.at(-1)! - at[0]);
  };

  it("keeps the best quality where a slow link, not the budget, paces an animated page", () => {
    const c = clock();
    // A link that is far away: 100 ms a request whatever its size, 30 KB
    // frames: 300 KB/s, under budget, though each frame's own wait would be
    // 73 ms. Smaller frames would come no faster.
    const shown = page(c, 20_000, 1, { latency: 100 }, { 80: 30 * KB, 65: 22 * KB, 50: 16 * KB });
    expect((30 * KB * 1000) / FRAME_BUDGET).toBeGreaterThan(FRAME_INTERVAL_MS);
    expect(shown.every((s) => s.quality === 80)).toBe(true);
    expect(shown.length).toBeGreaterThan(190);
  });

  it("still steps down over a slow link when the budget is what holds frames back", () => {
    const c = clock();
    // 90 KB at 80 waits 225 ms, longer than the 100 ms the link takes.
    const shown = page(c, 10_000, 1, { latency: 100 });
    expect([...new Set(shown.map((s) => s.quality))]).toEqual([80, 65, 50]);
    // At 50, 45 KB waits 112 ms from asking: the budget, just, over the link.
    const late = shown.filter((s) => s.at >= 5000);
    const spent = late.slice(0, -1).reduce((n, s) => n + s.bytes, 0);
    expect(spent / ((late.at(-1)!.at - late[0].at) / 1000)).toBeLessThanOrEqual(FRAME_BUDGET);
  });

  it("steps down where the link's throughput, not its latency, sets the pace: smaller frames come faster", () => {
    const c = clock();
    // A poor phone link: 300 KB/s and 20 ms. A 90 KB frame takes 320 ms, its
    // budget's wait only 225: the bytes themselves set the pace.
    const shown = page(c, 12_000, 1, { latency: 20, throughput: 300 * KB });
    expect([...new Set(shown.map((s) => s.quality))]).toEqual([80, 65, 50]);
    expect(shown.filter((s) => s.at >= 4000).every((s) => s.quality === 50)).toBe(true);
    // More frames a second at the same link: about 3 at 80, about 6 at 50.
    expect(rate(shown, 50)).toBeGreaterThan(1.8 * rate(shown, 80));
  });

  it("steps down small frames too, where the link is slower than even they are", () => {
    const c = clock();
    // 12 KB waits no longer than 33 ms for the budget, but takes 240 ms to
    // come at 50 KB/s: only the transfer says the bytes set the pace.
    const small = { 80: 12 * KB, 65: 9 * KB, 50: 6 * KB };
    expect((small[80] * 1000) / FRAME_BUDGET).toBeLessThanOrEqual(FRAME_INTERVAL_MS);
    const shown = page(c, 12_000, 1, { latency: 20, throughput: 50 * KB }, small);
    expect([...new Set(shown.map((s) => s.quality))]).toEqual([80, 65, 50]);
    expect(rate(shown, 50)).toBeGreaterThan(1.5 * rate(shown, 80));
  });

  it.each([1500, 4000])("keeps a page that changes every %i ms at the best quality, each change one frame", (every) => {
    const c = clock();
    const shown = page(c, 30_000, every);
    expect(shown.every((s) => s.quality === 80)).toBe(true);
    // No re-encode from a quality step: one frame per change.
    expect(shown).toHaveLength(Math.ceil(30_000 / every));
  });

  it("steps an animated page down, and a re-encode after the page stills does not count as held back", () => {
    const c = clock();
    // Every 20 ms: faster than any frame can be shown.
    const busy = page(c, 4000, 20);
    expect(busy.at(-1)!.quality).toBe(50);
    const before = busy.length;
    const calm = page(c, 12_000, 1_000_000);
    // Stepping back up re-encodes once per step, and only then.
    expect(calm.map((s) => s.quality)).toEqual([50, 65, 80]);
    expect(before).toBeGreaterThan(20);
  });

  it("steps back up 3 s after the last frame it held back once the page is still, and 3 s at each quality", () => {
    const c = clock();
    const shown = animate(c, 3000, (q) => sizes[q]);
    // The last animated frame was held back by the budget, as all before it.
    const lastHeld = shown.at(-1)!.at;
    expect(still(c, lastHeld + STEP_UP_AFTER_MS - 1).every((a) => a.quality === 50)).toBe(true);
    const asked = still(c, lastHeld + 3 * STEP_UP_AFTER_MS);
    const up = asked.find((a) => a.quality === 65)!.at;
    expect(up - lastHeld).toBeLessThan(STEP_UP_AFTER_MS + UNCHANGED_DELAY_MS);
    // Measured afresh at 65: another 3 s to the best.
    const best = asked.find((a) => a.quality === 80)!.at;
    expect(best - up).toBeGreaterThanOrEqual(STEP_UP_AFTER_MS);
    expect(best - up).toBeLessThan(STEP_UP_AFTER_MS + UNCHANGED_DELAY_MS);
  });

  it("steps up only while frames spend under half the budget, though none is held back", () => {
    const c = clock();
    // Down to 65 on a fast link.
    animate(c, 1500, (q) => sizes[q]);
    expect(c.pacer.next()).toBe(65);
    // A link 100 ms away showing 25 KB frames: never held back (62 ms waits),
    // but 250 KB/s, more than half the budget: 80 could tip it over.
    const busy = page(c, 8000, 1, { latency: 100 }, { 80: 25 * KB, 65: 25 * KB, 50: 25 * KB });
    expect(busy.every((s) => s.quality === 65)).toBe(true);
    // Smaller frames, 150 KB/s: up it goes.
    const light = page(c, 5000, 1, { latency: 100 }, { 80: 15 * KB, 65: 15 * KB, 50: 15 * KB });
    expect(light.at(-1)!.quality).toBe(80);
    // Once the last 3 s, partly the busy ones, spent under half the budget:
    // 1.4 s at 250 KB/s and 1.6 s at 150 KB/s.
    const up = light.find((s) => s.quality === 80)!.at - light[0].at;
    expect(up).toBeGreaterThan(1400);
    expect(up).toBeLessThan(1800);
  });

  it("does not step up while frames still spend half the budget, nor down for one big frame", () => {
    const c = clock();
    animate(c, 3000, (q) => sizes[q]);
    // Still animated at the lowest quality, using the whole budget.
    const shown = animate(c, 10_000, (q) => sizes[q]);
    expect(shown.every((s) => s.quality === 50)).toBe(true);
    // A single big frame among small ones is not a reason to step down.
    const d = clock();
    animate(d, 2000, () => 5 * KB);
    d.advance(d.pacer.frame(200 * KB));
    const after = animate(d, 2000, () => 5 * KB);
    expect(after.every((s) => s.quality === 80)).toBe(true);
  });
});

describe("coalesce", () => {
  it("merges only like with like", () => {
    expect(coalesce(move(1, 1), move(2, 2))).toEqual(move(2, 2));
    expect(coalesce(down(1, 1), move(2, 2))).toBeNull();
    expect(coalesce(move(1, 1), up(2, 2))).toBeNull();
    expect(coalesce(text("a"), keyDown("Enter"))).toBeNull();
    expect(coalesce({ case: "navigate", value: "a" }, { case: "navigate", value: "b" })).toBeNull();
  });
});

describe("tabs", () => {
  const tabs = [{ id: "a" }, { id: "b" }];

  it("shows the picked tab while it exists, else the agent's, else the first", () => {
    expect(shownTab(tabs, "a", "b")).toBe("b");
    expect(shownTab(tabs, "a", null)).toBe("a");
    expect(shownTab(tabs, "a", "gone")).toBe("a");
    expect(shownTab(tabs, "gone", null)).toBe("a");
    expect(shownTab([], "x", null)).toBe("x");
  });

  it("labels a tab by title, then host, then as new", () => {
    expect(tabLabel({ title: " Checkout ", url: "https://shop.example/pay" })).toBe("Checkout");
    expect(tabLabel({ title: "", url: "https://shop.example/pay" })).toBe("shop.example");
    expect(tabLabel({ title: "", url: "about:blank" })).toBe("New tab");
    expect(tabLabel({ title: "", url: "not a url" })).toBe("not a url");
  });
});

describe("zoom", () => {
  const stage = { width: 400, height: 300 };

  it("keeps the point under the fingers under them", () => {
    const zoom = pinchZoom(NO_ZOOM, { x: 100, y: 100 }, 100, { x: 100, y: 100 }, 200, stage);
    expect(zoom).toEqual({ scale: 2, x: -100, y: -100 });
    // That point: (100 - -100) / 2 = 100, still under (100, 100).
    const panned = pinchZoom(zoom, { x: 100, y: 100 }, 100, { x: 150, y: 120 }, 100, stage);
    expect(panned).toEqual({ scale: 2, x: -50, y: -80 });
  });

  it("stays between 1x and 4x and never shows past the content's edge", () => {
    expect(pinchZoom(NO_ZOOM, { x: 0, y: 0 }, 100, { x: 0, y: 0 }, 1000, stage).scale).toBe(4);
    expect(pinchZoom({ scale: 2, x: -100, y: -100 }, { x: 0, y: 0 }, 100, { x: 0, y: 0 }, 10, stage)).toEqual(NO_ZOOM);
    expect(clampZoom({ scale: 2, x: 50, y: -1000 }, stage)).toEqual({ scale: 2, x: 0, y: -300 });
  });
});

describe("pane width", () => {
  it("keeps the stored width within what leaves the conversation room", () => {
    expect(paneWidth(0, 1600, 264)).toEqual({ width: PANE_DEFAULT_WIDTH, max: 956 });
    expect(paneWidth(2000, 1600, 0)).toEqual({ width: 1220, max: 1220 });
    expect(paneWidth(100, 1600, 0).width).toBe(PANE_MIN_WIDTH);
    expect(paneWidth(500, 900, 264)).toEqual({ width: PANE_MIN_WIDTH, max: PANE_MIN_WIDTH });
    expect(paneWidth(Number.NaN, 1600, 0).width).toBe(PANE_DEFAULT_WIDTH);
  });
});
