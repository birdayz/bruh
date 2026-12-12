import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
  type RefObject,
} from "react";
import {
  ArrowDown,
  ArrowLeft,
  ArrowRight,
  ArrowUp,
  CornerDownLeft,
  Delete,
  EyeOff,
  Flag,
  Globe,
  Hand,
  Keyboard,
  LoaderCircle,
  Maximize2,
  Minimize2,
  Plus,
  RefreshCw,
  RotateCw,
  Undo2,
  X,
  ZoomOut,
} from "lucide-react";
import {
  BrowserControl,
  BrowserControlAction,
  BrowserHistory,
  BrowserPointer_Type,
  type BrowserStatus,
} from "@/gen/bruh/web/v1/web_pb";
import { binaryClient, client, Code, errorMessage, isCode } from "@/lib/rpc";
import {
  clampZoom,
  fetchFrame,
  FrameLoop,
  InputQueue,
  keyPress,
  KeyTracker,
  NO_ZOOM,
  PANE_MIN_WIDTH,
  URL_BYTES,
  utf8Length,
  pageScale,
  pinchZoom,
  shownTab,
  tabLabel,
  textEdit,
  toViewport,
  wheelPixels,
  type Frame,
  type InputEvent,
  type Point,
  type Rect,
  type Size,
  type Zoom,
} from "@/lib/browser";
import { LiveStream, type LiveState, type Peer } from "@/lib/browser-stream";
import { blurOutside, keyboardNeedsGesture } from "@/lib/layout";
import { PaneShell } from "./browser-shell";

const LONG_PRESS_MS = 550;
const DOUBLE_TAP_MS = 300;
const TAP_SLOP_PX = 10;
/** The soft keyboard needs something to delete for Backspace to be reported. */
const SENTINEL = "\u200b";
const mac = typeof navigator !== "undefined" && /Mac|iPhone|iPad|iPod/.test(navigator.platform || navigator.userAgent);

function useDocumentVisible(): boolean {
  const [visible, setVisible] = useState(() => typeof document === "undefined" || document.visibilityState !== "hidden");
  useEffect(() => {
    const changed = () => setVisible(document.visibilityState !== "hidden");
    document.addEventListener("visibilitychange", changed);
    return () => document.removeEventListener("visibilitychange", changed);
  }, []);
  return visible;
}

/** A finger rather than a mouse is the main way to point here. */
function useCoarsePointer(): boolean {
  const query = () => (typeof matchMedia === "function" ? matchMedia("(pointer: coarse)") : null);
  const [coarse, setCoarse] = useState(() => !!query()?.matches);
  useEffect(() => {
    const media = query();
    if (!media) return;
    const changed = () => setCoarse(media.matches);
    media.addEventListener?.("change", changed);
    return () => media.removeEventListener?.("change", changed);
  }, []);
  return coarse;
}

async function drawFrame(canvas: HTMLCanvasElement | null, frame: Frame): Promise<boolean> {
  if (!canvas) return false;
  let image: ImageBitmap | HTMLImageElement;
  let url: string | undefined;
  if (typeof createImageBitmap === "function") image = await createImageBitmap(frame.image);
  else {
    url = URL.createObjectURL(frame.image);
    const element = new Image();
    element.src = url;
    await element.decode();
    image = element;
  }
  try {
    const width = "naturalWidth" in image ? image.naturalWidth : image.width;
    const height = "naturalHeight" in image ? image.naturalHeight : image.height;
    if (canvas.width !== width) canvas.width = width;
    if (canvas.height !== height) canvas.height = height;
    const context = canvas.getContext("2d", { alpha: false });
    context?.drawImage(image, 0, 0);
    return !!context;
  } finally {
    if ("close" in image) image.close();
    if (url) URL.revokeObjectURL(url);
  }
}

type Frames = { shown: boolean; error: string | null };

/**
 * The browser's page, live: WebRTC video when it connects and renders, JPEG
 * frames while it does not. Nothing runs unless `active`.
 */
function useBrowserMedia({
  conversationId,
  agent,
  tab,
  running,
  active,
  webrtc,
  canvas,
  video,
}: {
  conversationId: string;
  agent: string;
  tab: string;
  /** Firefox runs; each run draws into a canvas of its own. */
  running: boolean;
  active: boolean;
  webrtc: boolean;
  canvas: RefObject<HTMLCanvasElement | null>;
  video: RefObject<HTMLVideoElement | null>;
}) {
  const [live, setLive] = useState<LiveState>("idle");
  const [liveError, setLiveError] = useState<string | null>(null);
  const [frames, setFrames] = useState<Frames>({ shown: false, error: null });
  const tabRef = useRef(tab);
  tabRef.current = tab;
  const stream = useMemo(() => {
    const stream: LiveStream = new LiveStream({
      rpc: {
        start: (tab) => client.startBrowserStream({ conversationId, agent, tab }),
        answer: (streamId, answerSdp) => client.answerBrowserStream({ conversationId, agent, streamId, answerSdp }),
        switchTab: (streamId, tab) => client.switchBrowserStream({ conversationId, agent, streamId, tab }),
        stop: (streamId) => client.stopBrowserStream({ conversationId, agent, streamId }),
      },
      createPeer: () => new RTCPeerConnection({ iceServers: [] }) as unknown as Peer,
      onStream: (media) => {
        const element = video.current;
        if (!element) return;
        element.srcObject = media;
        if (!media) return;
        void element.play().catch(() => {});
        // Live once a frame is on screen, not when the peer says connected.
        if (typeof (element as Partial<HTMLVideoElement>).requestVideoFrameCallback === "function") {
          element.requestVideoFrameCallback(() => {
            if (element.srcObject === media) stream.rendered();
          });
        } else {
          const check = () => {
            if (element.srcObject !== media) return done();
            if (element.videoWidth > 0) {
              stream.rendered();
              done();
            }
          };
          const done = () => {
            element.removeEventListener("playing", check);
            element.removeEventListener("resize", check);
          };
          element.addEventListener("playing", check);
          element.addEventListener("resize", check);
        }
      },
      onState: (state, error) => {
        setLive(state);
        setLiveError(error);
      },
    });
    return stream;
  }, [conversationId, agent, video]);
  const loop = useMemo(
    () =>
      new FrameLoop({
        fetch: ({ since, quality }, signal) =>
          fetchFrame({ conversation: conversationId, agent, tab: tabRef.current, quality, since }, signal),
        draw: (frame) => drawFrame(canvas.current, frame),
        onResult: (result) => {
          if (result.kind === "frame") setFrames((f) => (f.shown && !f.error ? f : { shown: true, error: null }));
          else if (result.kind === "unchanged") setFrames((f) => (f.error ? { ...f, error: null } : f));
          else if (result.kind === "error") setFrames((f) => (f.error === result.message ? f : { ...f, error: result.message }));
        },
      }),
    [conversationId, agent, canvas],
  );
  const wantLive = active && webrtc && typeof RTCPeerConnection !== "undefined";
  useEffect(() => {
    stream.set(wantLive, tab);
  }, [stream, wantLive, tab]);
  useEffect(() => () => stream.dispose(), [stream]);
  // Frames show while the video is not live, and stop as soon as it is.
  const wantFrames = active && live !== "live";
  useEffect(() => {
    if (wantFrames) loop.start();
    else loop.stop();
  }, [loop, wantFrames]);
  useEffect(() => () => loop.stop(), [loop]);
  const shownTabRef = useRef(tab);
  useEffect(() => {
    if (shownTabRef.current === tab) return;
    shownTabRef.current = tab;
    loop.restart();
  }, [loop, tab]);
  // A browser that stopped starts again on a blank canvas: nothing is shown,
  // and its first frame must not be skipped as unchanged from the last run.
  useEffect(() => {
    if (running) return;
    setFrames({ shown: false, error: null });
    loop.restart();
  }, [loop, running]);
  return { live, liveError, frames, retry: () => stream.retry() };
}

type ZoomControl = {
  get: () => Zoom;
  set: (zoom: Zoom) => void;
  /** The stage's unzoomed box. */
  box: () => Rect | null;
};

const pointer = (type: BrowserPointer_Type, p: Point, button = 0): InputEvent => ({
  case: "pointer",
  value: { type, x: p.x, y: p.y, button },
});
const BUTTON_BITS = [1, 4, 2, 8, 16];
const distance = (a: Point, b: Point) => Math.hypot(a.x - b.x, a.y - b.y);
const midpoint = (a: Point, b: Point) => ({ x: (a.x + b.x) / 2, y: (a.y + b.y) / 2 });

type Gesture =
  | { kind: "press"; id: number; start: Point; timer?: ReturnType<typeof setTimeout> }
  | { kind: "scroll"; id: number; last: Point; at: Point; scale: number }
  | { kind: "pan"; id: number; last: Point }
  | { kind: "pinch"; start: Zoom; mid: Point; distance: number }
  /** Ended its use; the fingers still down do nothing until lifted. */
  | { kind: "spent" };

/**
 * The surface over the page that turns pointer, wheel, touch and keyboard
 * input into browser input while the human is in control. A hidden text
 * field takes the keyboard: only an editable element receives IME
 * composition, paste and a soft keyboard's typing.
 */
function InputSurface({
  human,
  push,
  viewport,
  geometry,
  zoom,
  onHint,
  sink,
  coarse,
  agent,
}: {
  human: boolean;
  /** `onReply` hears whether the request carrying `event` left focus in something to type into. */
  push: (event: InputEvent, onReply?: (editable: boolean | undefined) => void) => void;
  viewport: Size;
  geometry: () => { box: Rect; content: Size } | null;
  zoom: ZoomControl;
  onHint: () => void;
  sink: RefObject<HTMLTextAreaElement | null>;
  coarse: boolean;
  agent: string;
}) {
  const surface = useRef<HTMLDivElement>(null);
  const humanRef = useRef(human);
  humanRef.current = human;
  const coarseRef = useRef(coarse);
  coarseRef.current = coarse;
  const pushRef = useRef(push);
  pushRef.current = push;
  const viewportRef = useRef(viewport);
  viewportRef.current = viewport;
  const buttons = useRef(new Set<number>());
  const last = useRef<Point>({ x: 0, y: 0 });
  const hover = useRef<Point | null>(null);
  const hoverFrame = useRef(0);
  const touches = useRef(new Map<number, Point>());
  const gesture = useRef<Gesture | null>(null);
  const lastTap = useRef(0);
  /** The field has focus because a tap landed in something to type into. */
  const keyboardByTap = useRef(false);

  /** An IME's candidates appear by the field: put it where typing goes. */
  const placeField = (client: Point) => {
    const field = sink.current;
    const box = surface.current?.getBoundingClientRect();
    if (!field || !box) return;
    field.style.left = `${client.x - box.left}px`;
    field.style.top = `${client.y - box.top}px`;
  };
  /**
   * As a phone's browser does: a tap into something to type into brings the
   * keyboard up, and a tap elsewhere puts away a keyboard a tap brought, not
   * one the keyboard button did. iOS opens it only from a gesture, so there
   * the button does it: a focus from here would show nothing, and the
   * button's first press would then hide that nothing.
   */
  const tapped = (editable: boolean | undefined) => {
    const field = sink.current;
    if (editable === undefined || !field || !humanRef.current) return;
    const focused = document.activeElement === field;
    if (editable && !focused) {
      if (keyboardNeedsGesture()) return;
      field.focus({ preventScroll: true });
      keyboardByTap.current = true;
    } else if (!editable && focused && keyboardByTap.current) field.blur();
  };

  const at = useCallback(
    (client: Point) => {
      const g = geometry();
      if (!g) return null;
      const p = toViewport(client, g.box, g.content, viewportRef.current);
      last.current = p;
      return p;
    },
    [geometry],
  );
  const releaseButtons = useCallback(() => {
    for (const button of buttons.current) pushRef.current(pointer(BrowserPointer_Type.UP, last.current, button));
    buttons.current.clear();
  }, []);

  // Wheel and touch defaults can only be prevented from native listeners.
  useEffect(() => {
    const element = surface.current;
    if (!element) return;
    const wheel = (e: WheelEvent) => {
      if (!humanRef.current) return;
      e.preventDefault();
      // A trackpad pinch: never the remote page's scroll.
      if (e.ctrlKey) return;
      const p = at({ x: e.clientX, y: e.clientY });
      if (!p) return;
      pushRef.current({ case: "wheel", value: { x: p.x, y: p.y, ...wheelPixels(e, viewportRef.current) } });
    };
    // No emulated mouse events, focus changes or clicks from fingers: the
    // pointer events below are the whole story, and the keyboard stays up.
    const touch = (e: TouchEvent) => e.preventDefault();
    element.addEventListener("wheel", wheel, { passive: false });
    element.addEventListener("touchstart", touch, { passive: false });
    return () => {
      element.removeEventListener("wheel", wheel);
      element.removeEventListener("touchstart", touch);
      cancelAnimationFrame(hoverFrame.current);
    };
  }, [at]);

  // The keyboard, through the hidden field.
  useEffect(() => {
    const field = sink.current;
    if (!field) return;
    const keys = new KeyTracker(mac);
    let composing = false;
    /** The field's contents as already typed into the browser. */
    let mirrored = SENTINEL;
    const reset = () => {
      field.value = SENTINEL;
      mirrored = SENTINEL;
      field.setSelectionRange(SENTINEL.length, SENTINEL.length);
    };
    reset();
    const send = (events: InputEvent[]) => {
      if (humanRef.current) for (const event of events) pushRef.current(event);
    };
    const keydown = (e: KeyboardEvent) => {
      // The app's own shortcuts are not for while typing into the page.
      e.stopPropagation();
      if (composing) return;
      const result = keys.down({
        key: e.key,
        code: e.code,
        ctrlKey: e.ctrlKey,
        altKey: e.altKey,
        metaKey: e.metaKey,
        shiftKey: e.shiftKey,
        repeat: e.repeat,
        isComposing: e.isComposing,
        keyCode: e.keyCode,
        altGraph: e.getModifierState?.("AltGraph"),
      });
      // Soft keyboards' characters are read from the field instead: some
      // insert them even when their key is prevented.
      if (coarseRef.current && result.events.some((event) => event.case === "text"))
        return send(result.events.filter((event) => event.case !== "text"));
      if (result.handled) e.preventDefault();
      send(result.events);
    };
    const keyup = (e: KeyboardEvent) => {
      e.stopPropagation();
      const result = keys.up({ key: e.key, code: e.code });
      if (result.handled) e.preventDefault();
      send(result.events);
    };
    const input = () => {
      // A desktop IME's half-composed text is not typing; a soft keyboard's
      // word in progress is, or nothing shows until the word ends.
      if (composing && !coarseRef.current) return;
      send(textEdit(mirrored, field.value));
      mirrored = field.value;
      if (!composing) reset();
    };
    const compositionstart = () => {
      composing = true;
    };
    const compositionend = () => {
      composing = false;
      send(textEdit(mirrored, field.value));
      reset();
    };
    const paste = (e: ClipboardEvent) => {
      e.preventDefault();
      e.stopPropagation();
      const text = e.clipboardData?.getData("text/plain");
      if (text) send([{ case: "text", value: text }]);
    };
    const blur = () => {
      keyboardByTap.current = false;
      composing = false;
      reset();
      send(keys.release());
    };

    field.addEventListener("keydown", keydown);
    field.addEventListener("keyup", keyup);
    field.addEventListener("input", input);
    field.addEventListener("compositionstart", compositionstart);
    field.addEventListener("compositionend", compositionend);
    field.addEventListener("paste", paste);
    field.addEventListener("blur", blur);
    return () => {
      field.removeEventListener("keydown", keydown);
      field.removeEventListener("keyup", keyup);
      field.removeEventListener("input", input);
      field.removeEventListener("compositionstart", compositionstart);
      field.removeEventListener("compositionend", compositionend);
      field.removeEventListener("paste", paste);
      field.removeEventListener("blur", blur);
    };
  }, [sink]);

  // Giving control back lets go of everything.
  useEffect(() => {
    if (human) return;
    buttons.current.clear();
    if (document.activeElement === sink.current) sink.current?.blur();
  }, [human, sink]);

  const stagePoint = (p: Point) => {
    const box = zoom.box();
    return box ? { x: p.x - box.left, y: p.y - box.top } : p;
  };

  const touchDown = (e: ReactPointerEvent) => {
    const point = { x: e.clientX, y: e.clientY };
    touches.current.set(e.pointerId, point);
    const g = gesture.current;
    if (touches.current.size === 1) {
      const press: Gesture = { kind: "press", id: e.pointerId, start: point };
      if (humanRef.current)
        press.timer = setTimeout(() => {
          if (gesture.current !== press) return;
          gesture.current = { kind: "spent" };
          const p = at(point);
          if (!p) return;
          // A long press is a right click, as on touch screens everywhere.
          navigator.vibrate?.(12);
          push(pointer(BrowserPointer_Type.MOVE, p));
          push(pointer(BrowserPointer_Type.DOWN, p, 2));
          push(pointer(BrowserPointer_Type.UP, p, 2));
        }, LONG_PRESS_MS);
      gesture.current = press;
    } else if (touches.current.size === 2) {
      if (g?.kind === "press") clearTimeout(g.timer);
      const [a, b] = [...touches.current.values()];
      gesture.current = {
        kind: "pinch",
        start: zoom.get(),
        mid: stagePoint(midpoint(a, b)),
        distance: distance(a, b),
      };
    }
  };
  const touchMove = (e: ReactPointerEvent) => {
    if (!touches.current.has(e.pointerId)) return;
    const point = { x: e.clientX, y: e.clientY };
    touches.current.set(e.pointerId, point);
    const g = gesture.current;
    const box = zoom.box();
    if (!g || !box) return;
    if (g.kind === "pinch") {
      const [a, b] = [...touches.current.values()];
      if (!b) return;
      zoom.set(pinchZoom(g.start, g.mid, g.distance, stagePoint(midpoint(a, b)), distance(a, b), box));
      return;
    }
    if (g.kind === "press" && g.id === e.pointerId) {
      if (distance(g.start, point) < TAP_SLOP_PX) return;
      clearTimeout(g.timer);
      const geo = geometry();
      const start = at(g.start);
      if (humanRef.current && geo && start)
        gesture.current = {
          kind: "scroll",
          id: g.id,
          last: g.start,
          at: start,
          scale: pageScale(geo.box, geo.content, viewportRef.current),
        };
      else if (zoom.get().scale > 1) gesture.current = { kind: "pan", id: g.id, last: g.start };
      else gesture.current = { kind: "spent" };
      touchMove(e);
      return;
    }
    if ((g.kind === "scroll" || g.kind === "pan") && g.id === e.pointerId) {
      const dx = point.x - g.last.x;
      const dy = point.y - g.last.y;
      g.last = point;
      if (g.kind === "pan") {
        const z = zoom.get();
        zoom.set(clampZoom({ ...z, x: z.x + dx, y: z.y + dy }, box));
        return;
      }
      // The page follows the finger, as a native scroll does: at the point
      // it started, so the same element keeps scrolling.
      push({ case: "wheel", value: { x: g.at.x, y: g.at.y, deltaX: -dx * g.scale, deltaY: -dy * g.scale } });
    }
  };
  const touchUp = (e: ReactPointerEvent, cancelled: boolean) => {
    if (!touches.current.delete(e.pointerId)) return;
    const g = gesture.current;
    if (g?.kind === "press" && g.id === e.pointerId) {
      clearTimeout(g.timer);
      gesture.current = { kind: "spent" };
      if (!cancelled) {
        const now = performance.now();
        if (zoom.get().scale > 1 && now - lastTap.current < DOUBLE_TAP_MS) {
          zoom.set(NO_ZOOM);
          lastTap.current = 0;
        } else {
          lastTap.current = now;
          if (!humanRef.current) onHint();
          else {
            const p = at(g.start);
            if (p?.inside) {
              placeField(g.start);
              push(pointer(BrowserPointer_Type.MOVE, p));
              push(pointer(BrowserPointer_Type.DOWN, p));
              push(pointer(BrowserPointer_Type.UP, p), tapped);
            }
          }
        }
      }
    } else if (g?.kind === "pinch" && touches.current.size < 2) {
      gesture.current = { kind: "spent" };
    }
    if (!touches.current.size) gesture.current = null;
  };

  return (
    <div
      ref={surface}
      className="browser-input"
      onContextMenu={(e) => e.preventDefault()}
      onPointerDown={(e) => {
        if (e.pointerType === "touch") return touchDown(e);
        // No text selection, middle-click autoscroll or stray focus.
        e.preventDefault();
        if (!humanRef.current) return onHint();
        placeField({ x: e.clientX, y: e.clientY });
        sink.current?.focus({ preventScroll: true });
        const p = at({ x: e.clientX, y: e.clientY });
        if (!p?.inside) return;
        e.currentTarget.setPointerCapture?.(e.pointerId);
        buttons.current.add(e.button);
        push(pointer(BrowserPointer_Type.MOVE, p));
        push(pointer(BrowserPointer_Type.DOWN, p, e.button));
      }}
      onPointerMove={(e) => {
        if (e.pointerType === "touch") return touchMove(e);
        if (!humanRef.current) return;
        const p = at({ x: e.clientX, y: e.clientY });
        if (!p) return;
        // Another button pressed or released while one is held.
        if (e.button >= 0 && buttons.current.size) {
          const down = (e.buttons & (BUTTON_BITS[e.button] ?? 0)) !== 0;
          if (down && !buttons.current.has(e.button)) {
            buttons.current.add(e.button);
            push(pointer(BrowserPointer_Type.DOWN, p, e.button));
          } else if (!down && buttons.current.has(e.button)) {
            buttons.current.delete(e.button);
            push(pointer(BrowserPointer_Type.UP, p, e.button));
          }
          return;
        }
        if (buttons.current.size) return push(pointer(BrowserPointer_Type.MOVE, p));
        if (!p.inside) return;
        // Hovering: at most a move a frame, the latest.
        hover.current = p;
        hoverFrame.current ||= requestAnimationFrame(() => {
          hoverFrame.current = 0;
          if (hover.current && humanRef.current && !buttons.current.size)
            pushRef.current(pointer(BrowserPointer_Type.MOVE, hover.current));
          hover.current = null;
        });
      }}
      onPointerUp={(e) => {
        if (e.pointerType === "touch") return touchUp(e, false);
        if (!buttons.current.delete(e.button)) return;
        const p = at({ x: e.clientX, y: e.clientY }) ?? last.current;
        push(pointer(BrowserPointer_Type.UP, p, e.button));
      }}
      onPointerCancel={(e) => {
        if (e.pointerType === "touch") return touchUp(e, true);
        releaseButtons();
      }}
      onLostPointerCapture={(e) => {
        if (e.pointerType !== "touch") releaseButtons();
      }}
    >
      <textarea
        ref={sink}
        className="browser-keys"
        aria-label="Type into the browser"
        tabIndex={human ? 0 : -1}
        autoCapitalize="off"
        autoCorrect="off"
        autoComplete="off"
        spellCheck={false}
        enterKeyHint="enter"
        rows={1}
      />
    </div>
  );
}

const SPECIAL_KEYS: { key: string; label: string; icon?: typeof ArrowUp }[] = [
  { key: "Escape", label: "Esc" },
  { key: "Tab", label: "Tab" },
  { key: "Enter", label: "Enter", icon: CornerDownLeft },
  { key: "Backspace", label: "Backspace", icon: Delete },
  { key: "ArrowLeft", label: "Left", icon: ArrowLeft },
  { key: "ArrowUp", label: "Up", icon: ArrowUp },
  { key: "ArrowDown", label: "Down", icon: ArrowDown },
  { key: "ArrowRight", label: "Right", icon: ArrowRight },
];

/**
 * Where the shown browser's ordered handback can be asked for from outside
 * the pane: true when `agent`'s browser is the one shown and it took over.
 */
export type Handback = { current: ((agent: string) => boolean) | null };

/** One agent's browser: its page, tabs, address and who drives it. */
function BrowserView({
  conversationId,
  status,
  mobile,
  onClose,
  handback,
}: {
  conversationId: string;
  status: BrowserStatus;
  mobile: boolean;
  onClose: () => void;
  handback?: Handback;
}) {
  const agent = status.agent;
  const human = status.control === BrowserControl.HUMAN;
  const visible = useDocumentVisible();
  const coarse = useCoarsePointer();
  const view = useRef<HTMLDivElement>(null);
  const stage = useRef<HTMLDivElement>(null);
  const viewportBox = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const video = useRef<HTMLVideoElement>(null);
  const sink = useRef<HTMLTextAreaElement>(null);
  const urlField = useRef<HTMLInputElement>(null);

  // Which tab is shown: the agent's, unless another was picked since it
  // last moved. Taking control starts from the agent's.
  const [picked, setPicked] = useState<string | null>(null);
  const tabIds = status.tabs.map((t) => t.id);
  const tabsKey = tabIds.join("\n");
  const knownTabs = useRef(new Set(tabIds));
  useEffect(() => setPicked(null), [status.activeTab, human]);
  useEffect(() => {
    const ids = tabsKey ? tabsKey.split("\n") : [];
    const opened = ids.find((id) => !knownTabs.current.has(id));
    knownTabs.current = new Set(ids);
    // A tab the human opened, or one the page opened for them.
    if (opened && human) setPicked(opened);
  }, [tabsKey, human]);
  const tab = shownTab(status.tabs, status.activeTab, picked);
  const tabRef = useRef(tab);
  tabRef.current = tab;
  const current = status.tabs.find((t) => t.id === tab);

  const active = status.running && visible;
  const media = useBrowserMedia({
    conversationId,
    agent,
    tab,
    running: status.running,
    active,
    webrtc: status.webrtc,
    canvas,
    video,
  });
  const liveRef = useRef(false);
  liveRef.current = media.live === "live";
  const framesShownRef = useRef(false);
  framesShownRef.current = media.frames.shown;

  const [toast, setToast] = useState<string | null>(null);
  const toastTimer = useRef<ReturnType<typeof setTimeout>>(undefined);
  const say = useCallback((message: string) => {
    setToast(message);
    clearTimeout(toastTimer.current);
    toastTimer.current = setTimeout(() => setToast(null), 4000);
  }, []);
  useEffect(() => () => clearTimeout(toastTimer.current), []);

  const humanRef = useRef(human);
  humanRef.current = human;
  /** Who wants to hear how the request carrying an event went. */
  const replies = useRef(new WeakMap<InputEvent, (editable: boolean | undefined) => void>());
  const queue = useMemo(() => {
    const queue: InputQueue = new InputQueue(
      async (tab, events) => {
        const response = await binaryClient.browserInput({ conversationId, agent, tab, events: events.map((kind) => ({ kind })) });
        // Queued events are never merged into a pointer's up, so this one is its own.
        for (const event of events) replies.current.get(event)?.(response.editable);
      },
      (error) => {
        if (isCode(error, Code.FailedPrecondition)) {
          queue.clear();
          say("You no longer have control of this browser.");
        } else say(errorMessage(error));
      },
    );
    return queue;
  }, [conversationId, agent, say]);
  const push = useCallback(
    (event: InputEvent, onReply?: (editable: boolean | undefined) => void) => {
      if (!humanRef.current) return;
      if (onReply) replies.current.set(event, onReply);
      queue.push(event, tabRef.current);
    },
    [queue],
  );
  useEffect(() => {
    if (!human) queue.clear();
  }, [human, queue]);

  const geometry = useCallback(() => {
    const live = liveRef.current;
    const element = live ? video.current : canvas.current;
    if (!element) return null;
    const content =
      live && video.current
        ? { width: video.current.videoWidth, height: video.current.videoHeight }
        : framesShownRef.current && canvas.current
          ? { width: canvas.current.width, height: canvas.current.height }
          : { width: 0, height: 0 };
    return { box: element.getBoundingClientRect(), content };
  }, []);

  const zoomState = useRef<Zoom>(NO_ZOOM);
  const [zoomed, setZoomed] = useState(false);
  const zoom = useMemo<ZoomControl>(
    () => ({
      get: () => zoomState.current,
      set: (z) => {
        zoomState.current = z;
        if (stage.current)
          stage.current.style.transform = z.scale > 1 ? `translate(${z.x}px, ${z.y}px) scale(${z.scale})` : "";
        setZoomed(z.scale > 1);
      },
      box: () => viewportBox.current?.getBoundingClientRect() ?? null,
    }),
    [],
  );

  // Taking control on a touch screen: its keyboard must type into the page,
  // never into an editable it last had outside the pane, the composer above all.
  useEffect(() => {
    if (human && (coarse || mobile)) blurOutside(view.current?.closest(".browser-pane") ?? view.current);
  }, [human, coarse, mobile]);

  const [hint, setHint] = useState(false);
  const hintTimer = useRef<ReturnType<typeof setTimeout>>(undefined);
  const showHint = useCallback(() => {
    setHint(true);
    clearTimeout(hintTimer.current);
    hintTimer.current = setTimeout(() => setHint(false), 4000);
  }, []);
  useEffect(() => () => clearTimeout(hintTimer.current), []);

  const [pending, setPending] = useState<"take" | "release" | "open" | null>(null);
  useEffect(() => {
    setPending((p) => (p === "take" || p === "release" ? null : p));
    if (human) setHint(false);
  }, [human]);
  useEffect(() => {
    if (status.running) setPending((p) => (p === "open" ? null : p));
  }, [status.running]);
  const control = useCallback(
    (action: BrowserControlAction, note = "") =>
      client.controlBrowser({ conversationId, agent, action, note, tab: tabRef.current }),
    [conversationId, agent],
  );
  const take = () => {
    setPending("take");
    control(BrowserControlAction.TAKE)
      .catch((e) => say(errorMessage(e)))
      .finally(() => setPending((p) => (p === "take" ? null : p)));
  };
  const release = async () => {
    setPending("release");
    // A tap's reply still to come must not bring the keyboard back up.
    replies.current = new WeakMap();
    // Keys up and queued input out before control goes back.
    sink.current?.blur();
    await Promise.race([queue.idle(), new Promise((r) => setTimeout(r, 1000))]);
    control(BrowserControlAction.RELEASE)
      .catch((e) => say(errorMessage(e)))
      .finally(() => setPending((p) => (p === "release" ? null : p)));
  };
  // The composer's "Return browser" goes through the same handback.
  const releaseRef = useRef(release);
  releaseRef.current = release;
  useEffect(() => {
    if (!handback) return;
    const handle = (name: string) => {
      if (name !== agent) return false;
      void releaseRef.current();
      return true;
    };
    handback.current = handle;
    return () => {
      if (handback.current === handle) handback.current = null;
    };
  }, [handback, agent]);
  const open = () => {
    setPending("open");
    client
      .openBrowser({ conversationId, agent })
      .catch((e) => {
        say(errorMessage(e));
        setPending(null);
      });
  };

  const [marking, setMarking] = useState(false);
  const [note, setNote] = useState("");
  // Private mode photographs nothing.
  useEffect(() => {
    if (status.privateMode) setMarking(false);
  }, [status.privateMode]);
  const mark = () => {
    const text = note.trim();
    setMarking(false);
    setNote("");
    control(BrowserControlAction.MARK, text)
      .then(() => say(text ? `Marked: ${text}` : "Moment marked."))
      .catch((e) => say(errorMessage(e)));
  };

  const [url, setUrl] = useState<string | null>(null);
  const navigate = (target: string) => {
    if (!target.trim()) return;
    // Refused by the server, and with it the input sent alongside.
    if (utf8Length(target.trim()) > URL_BYTES) return say("That address is too long.");
    push({ case: "navigate", value: target.trim() });
    setUrl(null);
    urlField.current?.blur();
  };

  // Polite news of who drives, for screen readers.
  const [announcement, setAnnouncement] = useState("");
  const firstControl = useRef(true);
  useEffect(() => {
    if (firstControl.current) {
      firstControl.current = false;
      return;
    }
    setAnnouncement(
      human
        ? "You're in control of the browser. The agent's browser actions are refused until you return it."
        : "The agent is driving the browser again.",
    );
  }, [human, agent]);

  const [fullscreen, setFullscreen] = useState(false);
  useEffect(() => {
    const changed = () => setFullscreen(!!view.current && document.fullscreenElement === view.current);
    document.addEventListener("fullscreenchange", changed);
    return () => document.removeEventListener("fullscreenchange", changed);
  }, []);
  const canFullscreen = !mobile && typeof document !== "undefined" && !!document.fullscreenEnabled;

  // The sheet follows the visual viewport so a soft keyboard does not
  // cover the keys bar or the page.
  useEffect(() => {
    const vv = window.visualViewport;
    const pane = view.current?.closest<HTMLElement>(".browser-pane");
    if (!mobile || !vv || !pane) return;
    const fit = () => {
      pane.style.setProperty("--browser-sheet-top", `${vv.offsetTop}px`);
      pane.style.setProperty("--browser-sheet-height", `${vv.height}px`);
    };
    fit();
    vv.addEventListener("resize", fit);
    vv.addEventListener("scroll", fit);
    return () => {
      vv.removeEventListener("resize", fit);
      vv.removeEventListener("scroll", fit);
      pane.style.removeProperty("--browser-sheet-top");
      pane.style.removeProperty("--browser-sheet-height");
    };
  }, [mobile]);

  const chip = !status.running
    ? { tone: "", label: "Not running" }
    : media.live === "live"
      ? { tone: "live", label: "Live" }
      : media.frames.error
        ? { tone: "error", label: media.frames.shown ? "Reconnecting" : "Can't connect", title: media.frames.error }
        : media.frames.shown
          ? {
              tone: "live",
              label: "Live · frames",
              title: !status.webrtc
                ? "Showing frames"
                : media.live === "failed" && media.liveError
                  ? `Live video failed: ${media.liveError} Showing frames.`
                  : "Live video is not connected; showing frames",
            }
          : { tone: "connecting", label: "Connecting" };
  const steps = status.recordedSteps;
  const markButton = (
    <button
      className={`browser-toggle ${marking ? "is-on" : ""}`}
      aria-expanded={marking}
      disabled={status.privateMode}
      onClick={() => setMarking(!marking)}
      title={status.privateMode ? "Nothing is marked or photographed in private mode" : "Mark this moment for the agent"}
    >
      <Flag size={14} />
      <span>Mark</span>
    </button>
  );

  return (
    <div ref={view} className="browser-view" data-agent={agent}>
      <header className="browser-header">
        <div className="browser-bar">
          <h2 className="browser-title">Browser</h2>
          <span className={chip.tone ? `browser-chip ${chip.tone}` : "browser-chip"} title={chip.title}>
            <i />
            {chip.label}
          </span>
          {status.running && (
            <span
              className="browser-mode"
              title={
                status.headless
                  ? "Firefox runs headless: no window on the host"
                  : "Firefox runs in a window on the host"
              }
            >
              {status.headless ? "Headless" : "Window"}
            </span>
          )}
          {status.running && status.webrtc && media.live === "failed" && (
            <button
              className="icon-button"
              onClick={media.retry}
              aria-label="Try live video again"
              title={media.liveError ? `Try live video again (${media.liveError})` : "Try live video again"}
            >
              <RefreshCw size={14} />
            </button>
          )}
          {steps > 0 && (
            <span
              className="browser-steps"
              title="Sent with your next message"
            >
              {steps.toLocaleString()} step{steps === 1 ? "" : "s"} recorded
            </span>
          )}
          <span className="browser-bar-spacer" />
          {canFullscreen && (
            <button
              className="icon-button"
              onClick={() =>
                void (fullscreen ? document.exitFullscreen() : view.current?.requestFullscreen())?.catch(() => {})
              }
              aria-label={fullscreen ? "Exit full screen" : "Full screen"}
              title={fullscreen ? "Exit full screen" : "Full screen"}
            >
              {fullscreen ? <Minimize2 size={15} /> : <Maximize2 size={15} />}
            </button>
          )}
          <button
            className="icon-button browser-close"
            onClick={onClose}
            aria-label="Close browser"
            title="Close browser"
          >
            <X size={mobile ? 19 : 16} />
          </button>
        </div>
        {status.running && (
          <>
            <div className="browser-tabs" role="tablist" aria-label="Tabs">
              {status.tabs.map((t) => (
                <div key={t.id} role="presentation" className={`browser-tab ${t.id === tab ? "is-shown" : ""}`}>
                  <button
                    role="tab"
                    aria-selected={t.id === tab}
                    title={t.url ? `${tabLabel(t)}\n${t.url}` : tabLabel(t)}
                    onClick={() => {
                      setPicked(t.id);
                      if (human && t.id !== status.activeTab) push({ case: "selectTab", value: t.id });
                    }}
                  >
                    {t.id === status.activeTab && !human && status.tabs.length > 1 && (
                      <i className="browser-tab-agent" title="The agent is here" />
                    )}
                    <span>{tabLabel(t)}</span>
                  </button>
                  {human && status.tabs.length > 1 && (
                    <button
                      className="browser-tab-close"
                      onClick={() => push({ case: "closeTab", value: t.id })}
                      aria-label={`Close tab ${tabLabel(t)}`}
                      title="Close tab"
                    >
                      <X size={11} />
                    </button>
                  )}
                </div>
              ))}
              {human && (
                <button
                  className="icon-button"
                  onClick={() => push({ case: "newTab", value: { url: "" } })}
                  aria-label="New tab"
                  title="New tab"
                >
                  <Plus size={14} />
                </button>
              )}
            </div>
            <div className="browser-nav">
              <button
                className="icon-button"
                disabled={!human}
                onClick={() => push({ case: "history", value: BrowserHistory.BACK })}
                aria-label="Back"
                title="Back"
              >
                <ArrowLeft size={15} />
              </button>
              <button
                className="icon-button"
                disabled={!human}
                onClick={() => push({ case: "history", value: BrowserHistory.FORWARD })}
                aria-label="Forward"
                title="Forward"
              >
                <ArrowRight size={15} />
              </button>
              <button
                className="icon-button"
                disabled={!human}
                onClick={() => push({ case: "history", value: BrowserHistory.RELOAD })}
                aria-label="Reload"
                title="Reload"
              >
                <RotateCw size={14} />
              </button>
              <form
                className="browser-url"
                onSubmit={(e) => {
                  e.preventDefault();
                  if (human && url !== null) navigate(url);
                }}
              >
                <Globe size={13} aria-hidden="true" />
                <input
                  ref={urlField}
                  value={url ?? current?.url ?? ""}
                  readOnly={!human}
                  onFocus={(e) => {
                    if (!human) return;
                    setUrl(e.currentTarget.value);
                    e.currentTarget.select();
                  }}
                  onBlur={() => setUrl(null)}
                  onChange={(e) => setUrl(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Escape") {
                      setUrl(null);
                      e.currentTarget.blur();
                    }
                  }}
                  aria-label={human ? "Address: type a URL and press Enter" : "Address"}
                  placeholder={human ? "Search or enter address" : ""}
                  inputMode="url"
                  enterKeyHint="go"
                  autoCapitalize="off"
                  autoCorrect="off"
                  autoComplete="off"
                  spellCheck={false}
                />
              </form>
            </div>
          </>
        )}
      </header>
      {status.running && (
        <div className={`browser-control ${human ? "is-human" : ""}`}>
          {human ? (
            <>
              <span className="browser-control-label">
                <Hand size={14} aria-hidden="true" />
                <span>
                  <strong>You're in control</strong>
                  <em>{status.privateMode ? "Private: not recording" : "The agent waits"}</em>
                </span>
              </span>
              <button
                className={`browser-toggle ${status.privateMode ? "is-private" : ""}`}
                aria-pressed={status.privateMode}
                onClick={() =>
                  control(status.privateMode ? BrowserControlAction.PRIVATE_OFF : BrowserControlAction.PRIVATE_ON).catch(
                    (e) => say(errorMessage(e)),
                  )
                }
                title={status.privateMode ? "Resume recording your steps" : "Pause recording while you enter something sensitive"}
              >
                <EyeOff size={14} />
                <span>Private</span>
              </button>
              {markButton}
              <button
                className="browser-primary"
                disabled={pending === "release"}
                onClick={() => void release()}
              >
                {pending === "release" ? <LoaderCircle size={14} className="animate-spin" /> : <Undo2 size={14} />}
                Return to agent
              </button>
            </>
          ) : (
            <>
              <span className="browser-control-label">
                <span>
                  <strong>The agent is driving</strong>
                  <em>Take control to use the page yourself</em>
                </span>
              </span>
              {/* Pointing something out needs no takeover. */}
              {markButton}
              <button className="browser-primary" disabled={pending === "take"} onClick={take}>
                {pending === "take" ? <LoaderCircle size={14} className="animate-spin" /> : <Hand size={14} />}
                {pending === "take" ? "Taking control…" : "Take control"}
              </button>
            </>
          )}
        </div>
      )}
      {status.running && marking && !status.privateMode && (
        <form
          className="browser-mark"
          onSubmit={(e) => {
            e.preventDefault();
            mark();
          }}
        >
          <input
            autoFocus
            value={note}
            onChange={(e) => setNote(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") setMarking(false);
            }}
            placeholder="Note for the agent (optional)"
            aria-label="Note for this moment"
            maxLength={500}
          />
          <button type="submit" className="browser-primary">
            <Flag size={13} />
            Mark
          </button>
          <button type="button" className="icon-button" onClick={() => setMarking(false)} aria-label="Cancel mark">
            <X size={14} />
          </button>
        </form>
      )}
      <div ref={viewportBox} className="browser-viewport">
        {status.running ? (
          <>
            <div ref={stage} className="browser-stage">
              {/* Behind the frames until live: hidden video may not decode. */}
              {/* A page, not a film: no picture-in-picture toggle over it, no remote playback. */}
              <video
                ref={video}
                className="browser-media"
                autoPlay
                muted
                playsInline
                disablePictureInPicture
                disableRemotePlayback
                aria-hidden="true"
              />
              <canvas ref={canvas} className="browser-media" hidden={media.live === "live"} aria-hidden="true" />
            </div>
            <InputSurface
              human={human}
              push={push}
              viewport={{ width: status.viewportWidth, height: status.viewportHeight }}
              geometry={geometry}
              zoom={zoom}
              onHint={showHint}
              sink={sink}
              coarse={coarse}
              agent={agent}
            />
            {media.live !== "live" && !media.frames.shown && (
              <div className="browser-loading" role="status">
                {media.frames.error ? (
                  <span>{media.frames.error}</span>
                ) : (
                  <>
                    <LoaderCircle size={18} className="animate-spin" aria-hidden="true" />
                    <span>Connecting to the browser…</span>
                  </>
                )}
              </div>
            )}
            {zoomed && (
              <button className="browser-unzoom" onClick={() => zoom.set(NO_ZOOM)} aria-label="Reset zoom" title="Reset zoom">
                <ZoomOut size={15} />
              </button>
            )}
            {hint && !human && (
              <div className="browser-hint" role="status">
                <span>The agent is driving this browser.</span>
                <button className="browser-primary" disabled={pending === "take"} onClick={take}>
                  <Hand size={14} />
                  Take control
                </button>
              </div>
            )}
          </>
        ) : (
          <div className="browser-empty">
            <Globe size={28} strokeWidth={1.6} aria-hidden="true" />
            <h3>The browser isn't running</h3>
            <p>The agent starts it when it needs the web. You can open it now to watch or take over.</p>
            <button className="browser-primary" disabled={pending === "open"} onClick={open}>
              {pending === "open" ? <LoaderCircle size={14} className="animate-spin" /> : <Globe size={14} />}
              {pending === "open" ? "Opening…" : "Open browser"}
            </button>
          </div>
        )}
        {toast && (
          <div className="browser-toast" role="status">
            {toast}
          </div>
        )}
      </div>
      {status.running && human && (coarse || mobile) && (
        <div className="browser-keybar" role="toolbar" aria-label="Keys">
          <button
            className="browser-key browser-keyboard"
            onPointerDown={(e) => e.preventDefault()}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => {
              const field = sink.current;
              if (!field) return;
              if (document.activeElement === field) field.blur();
              else field.focus();
            }}
            aria-label="Keyboard"
            title="Show or hide the keyboard"
          >
            <Keyboard size={16} />
          </button>
          {SPECIAL_KEYS.map(({ key, label, icon: Icon }) => (
            <button
              key={key}
              className="browser-key"
              // Keep the soft keyboard up.
              onPointerDown={(e) => e.preventDefault()}
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => keyPress(key).forEach((event) => push(event))}
              aria-label={label}
              title={label}
            >
              {Icon ? <Icon size={15} /> : label}
            </button>
          ))}
        </div>
      )}
      <div className="sr-only" aria-live="polite">
        {announcement}
      </div>
    </div>
  );
}

function ResizeHandle({
  width,
  min,
  max,
  onWidth,
}: {
  width: number;
  min: number;
  max: number;
  onWidth: (width: number, done: boolean) => void;
}) {
  const drag = useRef<{ x: number; width: number } | null>(null);
  const clamp = (w: number) => Math.round(Math.min(max, Math.max(min, w)));
  return (
    <div
      className="browser-resize"
      role="separator"
      aria-orientation="vertical"
      aria-label="Resize browser"
      aria-valuenow={width}
      aria-valuemin={min}
      aria-valuemax={max}
      tabIndex={0}
      onPointerDown={(e) => {
        e.preventDefault();
        e.currentTarget.setPointerCapture?.(e.pointerId);
        drag.current = { x: e.clientX, width };
      }}
      onPointerMove={(e) => {
        if (drag.current) onWidth(clamp(drag.current.width + drag.current.x - e.clientX), false);
      }}
      onPointerUp={(e) => {
        if (!drag.current) return;
        onWidth(clamp(drag.current.width + drag.current.x - e.clientX), true);
        drag.current = null;
      }}
      onPointerCancel={() => {
        drag.current = null;
        onWidth(width, true);
      }}
      onKeyDown={(e) => {
        const step = e.shiftKey ? 96 : 32;
        if (e.key === "ArrowLeft") onWidth(clamp(width + step), true);
        else if (e.key === "ArrowRight") onWidth(clamp(width - step), true);
        else return;
        e.preventDefault();
      }}
    />
  );
}

/**
 * The conversation's browsers: a split pane beside the conversation on wide
 * screens, a sheet over it on narrow ones.
 */
export default function BrowserPane({
  conversationId,
  agent,
  browser,
  mobile,
  width,
  maxWidth,
  onWidth,
  onClose,
  handback,
}: {
  conversationId: string;
  /** The agent whose conversation is viewed: the pane is its browser's. */
  agent: string;
  /** That agent's browser, if it has one. */
  browser: BrowserStatus | undefined;
  mobile: boolean;
  width: number;
  maxWidth: number;
  onWidth: (width: number, done: boolean) => void;
  onClose: () => void;
  handback?: Handback;
}) {
  return (
    <PaneShell mobile={mobile} width={width}>
      {!mobile && <ResizeHandle width={width} min={PANE_MIN_WIDTH} max={maxWidth} onWidth={onWidth} />}
      {browser ? (
        // Another agent is another view: its stream and frames stop with it.
        <BrowserView
          key={`${conversationId}\n${agent}`}
          conversationId={conversationId}
          status={browser}
          mobile={mobile}
          onClose={onClose}
          handback={handback}
        />
      ) : (
        <NoBrowser agent={agent} mobile={mobile} onClose={onClose} />
      )}
    </PaneShell>
  );
}

/** An agent without a browser tool: nothing to open or watch. */
function NoBrowser({ agent, mobile, onClose }: { agent: string; mobile: boolean; onClose: () => void }) {
  return (
    <div className="browser-view" data-agent={agent}>
      <header className="browser-header">
        <div className="browser-bar">
          <h2 className="browser-title">Browser</h2>
          <span className="browser-bar-spacer" />
          <button className="icon-button browser-close" onClick={onClose} aria-label="Close browser" title="Close browser">
            <X size={mobile ? 19 : 16} />
          </button>
        </div>
      </header>
      <div className="browser-viewport">
        <div className="browser-empty">
          <Globe size={28} strokeWidth={1.6} aria-hidden="true" />
          <h3>No browser</h3>
          <p>This agent's tools don't include one. Agents with a browser show theirs here when you view their conversation.</p>
        </div>
      </div>
    </div>
  );
}
