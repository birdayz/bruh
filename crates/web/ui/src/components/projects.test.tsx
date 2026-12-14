// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Chat } from "@/lib/chat";
import { describe as look, toProjects, usePinnedChats, useStarredProjects } from "@/lib/projects";
import { ChatList, ProjectTiles } from "./projects";

// Radix's own focus and portal mechanics are not under test, as in App's tests.
vi.mock("./ui/dropdown-menu", () => ({
  DropdownMenu: ({ children }: { children: React.ReactNode }) => <>{children}</>,
  DropdownMenuTrigger: ({ children }: { children: React.ReactNode }) => <>{children}</>,
  DropdownMenuContent: ({ children }: { children: React.ReactNode }) => <div role="menu">{children}</div>,
  DropdownMenuItem: ({ children, onClick }: { children: React.ReactNode; onClick?: () => void }) => <button role="menuitem" onClick={onClick}>{children}</button>,
}));

let root: Root;
let container: HTMLDivElement;
let observers: { callback: IntersectionObserverCallback; target?: Element }[] = [];

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  observers = [];
  vi.stubGlobal("IntersectionObserver", class {
    entry: { callback: IntersectionObserverCallback; target?: Element };
    constructor(callback: IntersectionObserverCallback) {
      this.entry = { callback };
      observers.push(this.entry);
    }
    observe(target: Element) { this.entry.target = target; }
    disconnect() { observers = observers.filter((entry) => entry !== this.entry); }
  });
  container = document.createElement("div");
  container.className = "chat-list";
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  document.body.innerHTML = "";
  vi.unstubAllGlobals();
});

const chats: Chat[] = Array.from({ length: 200 }, (_, i) => ({
  id: `chat-${i}`,
  title: `Conversation ${i}`,
  model: "mock",
  activity: Date.now() - i * 3_600_000,
  revision: 1n,
  cwd: "/work",
}));
const projectOf = () => look("/work");

async function render(onRename = vi.fn(), pinned: ReadonlySet<string> = new Set(), onPin = vi.fn()) {
  await act(async () =>
    root.render(
      <ChatList chats={chats} current="chat-3" projectOf={projectOf} showProject disabled={false} pinned={pinned} onOpen={() => {}} onRename={onRename} onPin={onPin} />,
    ),
  );
  return onRename;
}

it("lists the pinned first, under their own heading, and pins from a row", async () => {
  const onPin = vi.fn();
  await render(vi.fn(), new Set(["chat-40", "chat-9"]), onPin);
  const periods = [...container.querySelectorAll(".chat-period")].map((p) => p.textContent);
  expect(periods[0]).toBe("Pinned");
  const titles = [...container.querySelectorAll(".chat-title")].map((t) => t.textContent);
  // Among themselves, the pinned keep their order: the latest first.
  expect(titles.slice(0, 3)).toEqual(["Conversation 9", "Conversation 40", "Conversation 0"]);
  const pins = [...container.querySelectorAll<HTMLButtonElement>(".chat-pin")];
  expect(pins.slice(0, 3).map((p) => p.getAttribute("aria-pressed"))).toEqual(["true", "true", "false"]);
  await act(async () => pins[2].click());
  expect(onPin).toHaveBeenCalledWith("chat-0");
});

it("pins and unpins from a row's menu", async () => {
  const onPin = vi.fn();
  await render(vi.fn(), new Set(["chat-9"]), onPin);
  for (const [title, item] of [["Conversation 9", "Unpin conversation"], ["Conversation 7", "Pin conversation"]]) {
    const options = container.querySelector<HTMLButtonElement>(`[aria-label="Options for ${title}"]`)!;
    await act(async () => options.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    const entry = [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')].find((e) => e.textContent === item);
    expect(entry).toBeDefined();
    await act(async () => entry!.click());
  }
  expect(onPin.mock.calls).toEqual([["chat-9"], ["chat-7"]]);
});

it("renders the first rows, then more as the end of the list comes near", async () => {
  await render();
  expect(container.querySelectorAll(".chat-row")).toHaveLength(60);
  expect(container.querySelector(".chat-row.selected .chat-title")?.textContent).toBe("Conversation 3");
  expect(observers).toHaveLength(1);
  const [observer] = observers;
  expect(observer.target).toBe(container.querySelector(".chat-list-more"));
  await act(async () => observer.callback([{ isIntersecting: true, target: observer.target! } as IntersectionObserverEntry], {} as IntersectionObserver));
  // 60 and another 150 cover all 200.
  expect(container.querySelectorAll(".chat-row")).toHaveLength(200);
  expect(container.querySelector(".chat-list-more")).toBeNull();
  expect(observers).toHaveLength(0);
});

it("builds a row's menu only when it is opened, by keyboard or pointer", async () => {
  const onRename = await render();
  expect(document.querySelector('[role="menu"]')).toBeNull();
  const options = container.querySelector<HTMLButtonElement>('[aria-label="Options for Conversation 7"]')!;
  expect(options.getAttribute("aria-haspopup")).toBe("menu");
  await act(async () => options.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
  const rename = [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')].find((item) => item.textContent?.includes("Rename conversation"));
  expect(rename).toBeDefined();
  await act(async () => rename!.click());
  expect(onRename).toHaveBeenCalledWith(chats[7]);
});

it("lets Tab reach one row, the one last focused, and not every row", async () => {
  await render();
  const selects = () => [...container.querySelectorAll<HTMLButtonElement>(".chat-select")];
  const tabbable = () => selects().filter((row) => row.tabIndex === 0);
  // The open conversation to begin with.
  expect(tabbable()).toHaveLength(1);
  expect(tabbable()[0].closest(".chat-row")?.classList.contains("selected")).toBe(true);
  expect(container.querySelectorAll('.chat-menu[tabindex="0"]')).toHaveLength(1);
  await act(async () => selects()[10].focus());
  expect(tabbable()).toEqual([selects()[10]]);
  expect(selects()[3].getAttribute("aria-current")).toBe("true");
});

/** Twelve projects, the first the busiest. */
const busy: Chat[] = Array.from({ length: 12 }, (_, p) =>
  Array.from({ length: 20 - p }, (_, i) => ({
    id: `p${p}-${i}`,
    title: `Chat ${i}`,
    model: "mock",
    activity: Date.now() - i * 60_000,
    revision: 1n,
    cwd: `/work/p${p}`,
  })),
).flat();

function tiles(selected: string | null, projects = toProjects(busy, "/work/p0")) {
  return act(async () =>
    root.render(<ProjectTiles projects={projects} selected={selected} total={busy.length} disabled={false} onSelect={() => {}} />),
  );
}
const tileNames = () => [...container.querySelectorAll(".tile")].map((tile) => tile.querySelector("span")?.textContent);

it("shows the same number of tiles whichever project is picked, so that nothing below them moves", async () => {
  localStorage.clear();
  await tiles(null);
  const before = tileNames();
  expect(before).toHaveLength(6);
  expect(before[0]).toBe("All");
  // One outside the busiest takes the last place; it does not make a seventh.
  await tiles("/work/p9");
  expect(tileNames()).toHaveLength(6);
  expect(tileNames().slice(0, 5)).toEqual(before.slice(0, 5));
  expect(tileNames()[5]).toBe("p9");
  expect(container.querySelector(".tile.selected")?.getAttribute("title")).toBe("/work/p9");
  // Their heading is what shows the rest.
  const toggle = container.querySelector<HTMLButtonElement>(".tiles-toggle")!;
  expect(toggle.getAttribute("aria-expanded")).toBe("false");
  await act(async () => toggle.click());
  expect(toggle.getAttribute("aria-expanded")).toBe("true");
  expect(container.querySelector(".tile-grid")?.classList.contains("open")).toBe(true);
  expect(tileNames()).toHaveLength(13);
  expect(localStorage.getItem("bruh-projects-open")).toBe("1");
  localStorage.clear();
});

it("shows every project, with nothing to open, when there are not many", async () => {
  localStorage.clear();
  const few = toProjects(busy.filter((c) => ["/work/p0", "/work/p1", "/work/p2"].includes(c.cwd)), "/work/p0");
  await tiles("/work/p2", few);
  expect(tileNames()).toEqual(["All", "p0", "p1", "p2"]);
  expect(container.querySelector(".tiles-toggle")).toBeNull();
});

it("puts the starred projects first, and shows every one of them while folded", async () => {
  localStorage.clear();
  const starred = new Set(["/work/p11", "/work/p10", "/work/p9", "/work/p8", "/work/p7", "/work/p6"]);
  await tiles(null, toProjects(busy, "/work/p0", starred));
  // All, the six starred, and nothing more: the busiest give way to them.
  expect(tileNames()).toEqual(["All", "p6", "p7", "p8", "p9", "p10", "p11"]);
  const marked = [...container.querySelectorAll(".tile")].filter((tile) => tile.querySelector(".tile-star"));
  expect(marked).toHaveLength(6);
  expect(marked[0].textContent).toContain(", starred");
  // One starred project leads; the busiest fill the rest as before.
  await tiles(null, toProjects(busy, "/work/p0", new Set(["/work/p11"])));
  expect(tileNames()).toEqual(["All", "p11", "p0", "p1", "p2", "p3"]);
});

it("keeps the starred projects in this browser, and follows another tab's changes", async () => {
  localStorage.clear();
  let state: [ReadonlySet<string>, (cwd: string) => void] = [new Set(), () => {}];
  function Probe() {
    state = useStarredProjects();
    return null;
  }
  await act(async () => root.render(<Probe />));
  expect([...state[0]]).toEqual([]);
  await act(async () => state[1]("/work/a"));
  await act(async () => state[1]("/work/b"));
  expect([...state[0]]).toEqual(["/work/a", "/work/b"]);
  expect(JSON.parse(localStorage.getItem("bruh-starred-projects")!)).toEqual(["/work/a", "/work/b"]);
  await act(async () => state[1]("/work/a"));
  expect([...state[0]]).toEqual(["/work/b"]);
  // Another tab unstars the last one.
  await act(async () => {
    localStorage.removeItem("bruh-starred-projects");
    window.dispatchEvent(new StorageEvent("storage", { key: "bruh-starred-projects" }));
  });
  expect([...state[0]]).toEqual([]);
  expect(localStorage.getItem("bruh-starred-projects")).toBeNull();
  // What cannot be read is no star at all.
  localStorage.setItem("bruh-starred-projects", "{not json");
  await act(async () => root.unmount());
  root = createRoot(container);
  await act(async () => root.render(<Probe />));
  expect(state[0].size).toBe(0);
  localStorage.clear();
});

it("keeps the pinned conversations in this browser, apart from the stars", async () => {
  localStorage.clear();
  let state: [ReadonlySet<string>, (id: string) => void] = [new Set(), () => {}];
  function Probe() {
    state = usePinnedChats();
    return null;
  }
  await act(async () => root.render(<Probe />));
  await act(async () => state[1]("chat-1"));
  expect(JSON.parse(localStorage.getItem("bruh-pinned-chats")!)).toEqual(["chat-1"]);
  expect(localStorage.getItem("bruh-starred-projects")).toBeNull();
  // Another tab pins one more.
  await act(async () => {
    localStorage.setItem("bruh-pinned-chats", JSON.stringify(["chat-1", "chat-2"]));
    window.dispatchEvent(new StorageEvent("storage", { key: "bruh-pinned-chats" }));
  });
  expect([...state[0]]).toEqual(["chat-1", "chat-2"]);
  await act(async () => state[1]("chat-1"));
  await act(async () => state[1]("chat-2"));
  expect(localStorage.getItem("bruh-pinned-chats")).toBeNull();
  localStorage.clear();
});
