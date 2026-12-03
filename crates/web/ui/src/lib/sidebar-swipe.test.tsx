// @vitest-environment jsdom
import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { FLING, releaseVelocity, settlesOpen, useSidebarSwipe } from "./sidebar-swipe";

let root: Root;
let container: HTMLDivElement;

function Harness({ enabled = true }: { enabled?: boolean }) {
  const [open, setOpen] = useState(false);
  const [layout, setLayout] = useState<HTMLDivElement | null>(null);
  useSidebarSwipe(layout, { enabled, open, onSettle: setOpen });
  return (
    <div ref={setLayout} className={`app-layout ${open ? "" : "sidebar-hidden"}`}>
      <button className="sidebar-scrim" onClick={() => setOpen(false)} />
      <aside className="sidebar">
        <input className="search" />
      </aside>
      <main>
        <p className="text">A reply</p>
        <pre className="code" style={{ overflowX: "auto" }}>
          wide code
        </pre>
        <textarea className="composer" />
      </main>
    </div>
  );
}

beforeEach(async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  await act(async () => root.render(<Harness />));
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

const layout = () => container.querySelector(".app-layout")!;
const isOpen = () => !layout().classList.contains("sidebar-hidden");
const el = (selector: string) => container.querySelector<HTMLElement>(selector)!;

/** One touch event at (x, y), `t` ms in; `fingers` more already down. */
function touch(target: Element, type: string, [x, y, t]: [number, number, number], fingers = 0) {
  const event = new Event(type, { bubbles: true, cancelable: true });
  const point = { identifier: fingers, clientX: x, clientY: y };
  const others = Array.from({ length: fingers }, (_, i) => ({ identifier: i, clientX: x, clientY: y }));
  const touches = type === "touchend" || type === "touchcancel" ? others : [...others, point];
  Object.defineProperties(event, {
    touches: { value: touches },
    changedTouches: { value: [point] },
    timeStamp: { value: t },
  });
  act(() => {
    target.dispatchEvent(event);
  });
  return event;
}

/** Down at the first point, through the middle ones, up at the last. */
function swipe(target: Element, points: [number, number, number][]) {
  touch(target, "touchstart", points[0]);
  const moves = points.slice(1, -1).map((p) => touch(target, "touchmove", p));
  touch(target, "touchend", points.at(-1)!);
  return moves;
}

it("measures the release speed over the last tenth of a second", () => {
  expect(releaseVelocity([])).toBe(0);
  expect(releaseVelocity([{ x: 10, t: 0 }])).toBe(0);
  expect(releaseVelocity([{ x: 0, t: 0 }, { x: 50, t: 50 }, { x: 100, t: 100 }])).toBe(1);
  // Held still before letting go: no fling, whatever came before.
  expect(releaseVelocity([{ x: 0, t: 0 }, { x: 200, t: 50 }, { x: 200, t: 400 }])).toBe(0);
});

it("settles the way it was flung, or else on the nearer side", () => {
  expect(settlesOpen(0.1, FLING)).toBe(true);
  expect(settlesOpen(0.9, -FLING)).toBe(false);
  expect(settlesOpen(0.6, 0)).toBe(true);
  expect(settlesOpen(0.4, FLING / 2)).toBe(false);
});

it("pulls the sidebar open under the finger from anywhere on the page, and pushes it closed again", () => {
  const text = el(".text");
  touch(text, "touchstart", [100, 300, 0]);
  // Within the slop nothing is decided, and nothing is held back.
  expect(touch(text, "touchmove", [106, 301, 10]).defaultPrevented).toBe(false);
  expect(layout().hasAttribute("data-sidebar-drag")).toBe(false);
  // Sideways, to the right: the drawer follows, the page does not scroll.
  expect(touch(text, "touchmove", [140, 302, 30]).defaultPrevented).toBe(true);
  expect(layout().hasAttribute("data-sidebar-drag")).toBe(true);
  expect(el(".sidebar").style.transform).toBe(`translateX(${(40 / 272 - 1) * 100}%)`);
  expect(el(".sidebar-scrim").style.opacity).toBe(String(40 / 272));
  touch(text, "touchmove", [260, 305, 60]);
  // Past half way and held there: it opens, and the stylesheet takes over.
  touch(text, "touchend", [260, 305, 200]);
  expect(isOpen()).toBe(true);
  expect(layout().hasAttribute("data-sidebar-drag")).toBe(false);
  expect(el(".sidebar").style.transform).toBe("");
  expect(el(".sidebar-scrim").style.opacity).toBe("");

  // Flung back to the left on the drawer: closed.
  swipe(el(".search"), [[250, 200, 1000], [230, 201, 1010], [150, 202, 1040], [150, 202, 1050]]);
  expect(isOpen()).toBe(false);
});

it("opens on a short fling but springs back from a short, slow drag", () => {
  swipe(el(".text"), [[100, 300, 0], [115, 300, 50], [160, 300, 400], [160, 300, 700]]);
  expect(isOpen()).toBe(false);
  expect(layout().hasAttribute("data-sidebar-drag")).toBe(false);
  expect(el(".sidebar").style.transform).toBe("");

  swipe(el(".text"), [[100, 300, 1000], [115, 300, 1010], [160, 300, 1040], [160, 300, 1045]]);
  expect(isOpen()).toBe(true);
});

it("leaves vertical scrolling, the wrong way and long presses to the page", () => {
  const [, scroll] = swipe(el(".text"), [[100, 300, 0], [110, 340, 20], [250, 360, 40], [250, 360, 60]]);
  expect(scroll.defaultPrevented).toBe(false);
  expect(isOpen()).toBe(false);

  const [left] = swipe(el(".text"), [[200, 300, 100], [150, 300, 120], [150, 300, 130]]);
  expect(left.defaultPrevented).toBe(false);
  expect(isOpen()).toBe(false);

  // Held, then moved: selecting text.
  swipe(el(".text"), [[100, 300, 1000], [250, 300, 1700], [250, 300, 1710]]);
  expect(isOpen()).toBe(false);
});

it("lets content that can still scroll that way have the swipe", () => {
  const code = el(".code");
  Object.defineProperties(code, {
    scrollWidth: { configurable: true, value: 600 },
    clientWidth: { configurable: true, value: 300 },
    scrollLeft: { configurable: true, writable: true, value: 120 },
  });
  const [moved] = swipe(code, [[100, 300, 0], [160, 300, 20], [160, 300, 30]]);
  expect(moved.defaultPrevented).toBe(false);
  expect(isOpen()).toBe(false);

  // Scrolled to its start, it has nothing more that way: the sidebar opens.
  code.scrollLeft = 0;
  swipe(code, [[100, 300, 100], [160, 300, 120], [260, 300, 140], [260, 300, 145]]);
  expect(isOpen()).toBe(true);
});

it("springs back for a second finger", () => {
  const text = el(".text");
  touch(text, "touchstart", [100, 300, 0]);
  touch(text, "touchmove", [250, 300, 20]);
  touch(text, "touchstart", [200, 400, 30], 1);
  expect(isOpen()).toBe(false);
  expect(layout().hasAttribute("data-sidebar-drag")).toBe(false);
  expect(el(".sidebar").style.transform).toBe("");
});

it("follows a touch whose target a re-render took out of the page", () => {
  const text = el(".text");
  touch(text, "touchstart", [100, 300, 0]);
  touch(text, "touchmove", [140, 300, 20]);
  text.remove();
  touch(text, "touchmove", [260, 300, 40]);
  touch(text, "touchend", [260, 300, 200]);
  expect(isOpen()).toBe(true);
  expect(layout().hasAttribute("data-sidebar-drag")).toBe(false);
});

it("swallows the click a swipe may leave behind, and only that one", () => {
  swipe(el(".text"), [[100, 300, 0], [140, 300, 20], [260, 300, 40], [260, 300, 200]]);
  expect(isOpen()).toBe(true);
  act(() => el(".sidebar-scrim").click());
  expect(isOpen()).toBe(true);
  act(() => el(".sidebar-scrim").click());
  expect(isOpen()).toBe(false);
});

it("does nothing while disabled", async () => {
  await act(async () => root.render(<Harness enabled={false} />));
  const [moved] = swipe(el(".text"), [[100, 300, 0], [160, 300, 20], [260, 300, 40], [260, 300, 200]]);
  expect(moved.defaultPrevented).toBe(false);
  expect(isOpen()).toBe(false);
});
