// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Chat } from "@/lib/chat";
import { describe as look, toProjects } from "@/lib/projects";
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

async function render(onRename = vi.fn()) {
  await act(async () =>
    root.render(
      <ChatList chats={chats} current="chat-3" projectOf={projectOf} showProject disabled={false} onOpen={() => {}} onRename={onRename} />,
    ),
  );
  return onRename;
}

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
