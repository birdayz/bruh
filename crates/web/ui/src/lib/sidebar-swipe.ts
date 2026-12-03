import { useEffect, useRef } from "react";
import { flushSync } from "react-dom";
import { blurOutside } from "./layout";

/** How far a touch moves before it counts as a drag one way or the other. */
const SLOP = 10;
/** A drag this much more sideways than up or down is a swipe, not a scroll. */
const SIDEWAYS = 1.4;
/** Release speed, in CSS pixels per millisecond, that decides by direction alone. */
export const FLING = 0.3;
/** How far back the release speed looks, in milliseconds. */
const RECENT = 100;
/** A touch held still this long before moving is a long press: selecting text. */
const HOLD = 500;
/** How long after a swipe a click it may have caused is ignored. */
const QUIET = 400;

export type Sample = { x: number; t: number };

/** The finger's speed over the last `RECENT` ms, px/ms; 0 if it stood still. */
export function releaseVelocity(samples: Sample[]): number {
  const last = samples.at(-1);
  if (!last) return 0;
  const first = samples.find((s) => last.t - s.t <= RECENT) ?? last;
  const dt = last.t - first.t;
  return dt > 0 ? (last.x - first.x) / dt : 0;
}

/** Where a released drag settles: a fling goes its way, anything else to the nearer side. */
export function settlesOpen(progress: number, velocity: number): boolean {
  if (Math.abs(velocity) >= FLING) return velocity > 0;
  return progress >= 0.5;
}

/**
 * Something between the touch and `root` wants this drag: content that can
 * still scroll that way (wide code, a table), or a surface that takes raw
 * touches (`touch-action: none`).
 */
export function claimed(target: Element, root: Element, dx: number): boolean {
  for (let el: Element | null = target; el && el !== root; el = el.parentElement) {
    if (el.matches("input[type=range]")) return true;
    const style = getComputedStyle(el);
    if (style.touchAction === "none") return true;
    const room = el.scrollWidth - el.clientWidth;
    if (room > 1 && /auto|scroll/.test(style.overflowX)) {
      if (dx > 0 ? el.scrollLeft > 0.5 : el.scrollLeft < room - 0.5) return true;
    }
  }
  return false;
}

type Drag = {
  id: number;
  x: number;
  y: number;
  t: number;
  /** Whether the sidebar was open when the touch began. */
  open: boolean;
  target: Element;
  locked: boolean;
  width: number;
  /** 0 is closed, 1 open. */
  progress: number;
  samples: Sample[];
};

const clamp = (value: number) => Math.min(1, Math.max(0, value));

/**
 * The phone's sidebar follows a sideways swipe: to the right anywhere on the
 * page pulls it open, to the left on it or the dimmed page pushes it closed.
 * While the finger is down the drawer (`.sidebar`) and its scrim
 * (`.sidebar-scrim`) are moved inline, with `data-sidebar-drag` on `root`
 * holding their transitions; on release `onSettle` gets the side it lands on
 * and the stylesheet's transition takes it the rest of the way.
 */
export function useSidebarSwipe(
  root: HTMLElement | null,
  { enabled, open, onSettle }: { enabled: boolean; open: boolean; onSettle: (open: boolean) => void },
): void {
  const current = useRef({ open, onSettle });
  current.current = { open, onSettle };
  useEffect(() => {
    if (!enabled || !root) return;
    let drag: Drag | null = null;
    let quietUntil = 0;
    const parts = () =>
      [root.querySelector<HTMLElement>(".sidebar"), root.querySelector<HTMLElement>(".sidebar-scrim")] as const;
    const paint = (progress: number) => {
      const [panel, scrim] = parts();
      if (panel) panel.style.transform = `translateX(${(progress - 1) * 100}%)`;
      if (scrim) scrim.style.opacity = String(progress);
    };
    const letGo = () => {
      for (const el of parts()) {
        el?.style.removeProperty("transform");
        el?.style.removeProperty("opacity");
      }
      root.removeAttribute("data-sidebar-drag");
    };
    // The class goes first, so the transition starts from where the finger left it.
    const settle = (open: boolean) => {
      if (open) blurOutside(parts()[0]);
      flushSync(() => current.current.onSettle(open));
      letGo();
    };
    // A touch keeps its first target even once a re-render (a streamed reply,
    // say) takes that out of the page, and then nothing reaches `root`: the
    // target is followed too, each event handled once.
    let seen: Event | null = null;
    let followed: HTMLElement | null = null;
    const follow = (target: Element | null) => {
      followed?.removeEventListener("touchmove", move);
      followed?.removeEventListener("touchend", end);
      followed?.removeEventListener("touchcancel", end);
      followed = target === root ? null : (target as HTMLElement | null);
      followed?.addEventListener("touchmove", move, { passive: false });
      followed?.addEventListener("touchend", end, { passive: true });
      followed?.addEventListener("touchcancel", end, { passive: true });
    };
    const ours = (e: TouchEvent) => {
      if (e === seen || !drag) return undefined;
      seen = e;
      return Array.from(e.changedTouches).find((t) => t.identifier === drag!.id);
    };

    const start = (e: TouchEvent) => {
      // A second finger is a pinch, and a touch that went unseen to its end
      // is over: either way back to where it began.
      const was = drag;
      drag = null;
      follow(null);
      if (was?.locked) settle(was.open);
      if (e.touches.length !== 1 || !(e.target instanceof Element)) return;
      // A zoomed page pans sideways.
      if ((window.visualViewport?.scale ?? 1) > 1.01) return;
      const touch = e.touches[0];
      follow(e.target);
      drag = {
        id: touch.identifier,
        x: touch.clientX,
        y: touch.clientY,
        t: e.timeStamp,
        open: current.current.open,
        target: e.target,
        locked: false,
        width: 0,
        progress: 0,
        samples: [],
      };
    };
    const move = (e: TouchEvent) => {
      const touch = ours(e);
      if (!drag || !touch) return;
      const dx = touch.clientX - drag.x;
      const dy = touch.clientY - drag.y;
      if (!drag.locked) {
        if (Math.hypot(dx, dy) < SLOP) return;
        const toward = drag.open ? dx < 0 : dx > 0;
        if (
          !toward ||
          Math.abs(dx) < Math.abs(dy) * SIDEWAYS ||
          // The page already scrolls with it.
          !e.cancelable ||
          e.timeStamp - drag.t > HOLD ||
          claimed(drag.target, root, dx)
        ) {
          drag = null;
          follow(null);
          return;
        }
        drag.locked = true;
        drag.width = parts()[0]?.getBoundingClientRect().width || Math.min(272, window.innerWidth * 0.84);
        root.setAttribute("data-sidebar-drag", "");
      }
      e.preventDefault();
      drag.progress = clamp((drag.open ? 1 : 0) + dx / drag.width);
      drag.samples.push({ x: touch.clientX, t: e.timeStamp });
      if (drag.samples.length > 32) drag.samples.shift();
      paint(drag.progress);
    };
    const end = (e: TouchEvent) => {
      const touch = ours(e);
      if (!drag || !touch) return;
      const was = drag;
      drag = null;
      follow(null);
      if (!was.locked) return;
      quietUntil = performance.now() + QUIET;
      if (e.type === "touchcancel") return settle(was.open);
      was.samples.push({ x: touch.clientX, t: e.timeStamp });
      settle(settlesOpen(was.progress, releaseVelocity(was.samples)));
    };
    const click = (e: MouseEvent) => {
      if (performance.now() >= quietUntil) return;
      quietUntil = 0;
      e.preventDefault();
      e.stopPropagation();
    };
    root.addEventListener("touchstart", start, { passive: true });
    root.addEventListener("touchmove", move, { passive: false });
    root.addEventListener("touchend", end, { passive: true });
    root.addEventListener("touchcancel", end, { passive: true });
    root.addEventListener("click", click, true);
    return () => {
      root.removeEventListener("touchstart", start);
      root.removeEventListener("touchmove", move);
      root.removeEventListener("touchend", end);
      root.removeEventListener("touchcancel", end);
      root.removeEventListener("click", click, true);
      follow(null);
      if (drag?.locked) letGo();
      drag = null;
    };
  }, [enabled, root]);
}
