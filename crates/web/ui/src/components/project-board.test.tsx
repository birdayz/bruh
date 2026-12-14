// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Chat } from "@/lib/chat";
import { describe as look } from "@/lib/projects";
import { ProjectChats, RecentChats } from "./projects";

let root: Root;
let container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

const now = Date.now();
const chats = (n: number, cwd = "/work/alpha"): Chat[] =>
  Array.from({ length: n }, (_, i) => ({
    id: `c${i}`,
    title: `Conversation ${i}`,
    model: "mock",
    activity: now - (i + 1) * 3_600_000,
    revision: 1n,
    cwd,
  }));
const alpha = look("/work/alpha");
const projectOf = (chat: Chat) => look(chat.cwd);
const q = <T extends Element = HTMLElement>(selector: string) => container.querySelector<T>(selector);
const all = <T extends Element = HTMLElement>(selector: string) => [...container.querySelectorAll<T>(selector)];

async function page(list: Chat[], onOpen = vi.fn(), disabled = false) {
  await act(async () =>
    root.render(<ProjectChats project={alpha} chats={list} projectOf={projectOf} disabled={disabled} onOpen={onOpen} />),
  );
  return onOpen;
}

it("lists a project's conversations in a labelled section, the count in its heading", async () => {
  await page(chats(3));
  const section = q('section[aria-label="Conversations in alpha"]')!;
  expect(section.querySelector("h2")?.textContent).toBe("Conversations in alpha 3");
  expect(all(".recent-title").map((t) => t.textContent)).toEqual(["Conversation 0", "Conversation 1", "Conversation 2"]);
  expect(q(".board-more")).toBeNull();
});

it("opens a conversation from its row, and not while the page is busy", async () => {
  const onOpen = await page(chats(2));
  await act(async () => all<HTMLButtonElement>(".recent-row")[1].click());
  expect(onOpen).toHaveBeenCalledWith("c1");
  await page(chats(2), onOpen, true);
  expect(all<HTMLButtonElement>(".recent-row").every((row) => row.disabled)).toBe(true);
});

it("shows the first twelve and all on request", async () => {
  await page(chats(30));
  expect(all(".recent-row")).toHaveLength(12);
  const more = q<HTMLButtonElement>(".board-more")!;
  expect(more.textContent).toBe("Show all 30 conversations");
  expect(more.getAttribute("aria-expanded")).toBe("false");
  await act(async () => more.click());
  expect(all(".recent-row")).toHaveLength(30);
  expect(more.textContent).toBe("Show fewer conversations");
  await act(async () => more.click());
  expect(all(".recent-row")).toHaveLength(12);
});

it("lists the pinned first, always shown, each row with its pin", async () => {
  const onPin = vi.fn();
  const onOpen = vi.fn();
  const pinned = new Set(["c20", "c2", "c25"]);
  await act(async () =>
    root.render(
      <ProjectChats project={alpha} chats={chats(30)} projectOf={projectOf} disabled={false} pinned={pinned} onOpen={onOpen} onPin={onPin} />,
    ),
  );
  const titles = all(".recent-title").map((t) => t.textContent);
  expect(titles.slice(0, 4)).toEqual(["Conversation 2", "Conversation 20", "Conversation 25", "Conversation 0"]);
  expect(titles).toHaveLength(12);
  const pins = all<HTMLButtonElement>(".recent-pin");
  expect(pins.map((p) => p.getAttribute("aria-pressed")).slice(0, 4)).toEqual(["true", "true", "true", "false"]);
  await act(async () => pins[0].click());
  expect(onPin).toHaveBeenCalledWith("c2");
  // Pinning opens nothing.
  expect(onOpen).not.toHaveBeenCalled();
});

it("does not offer more when twelve conversations are all there are", async () => {
  await page(chats(12));
  expect(all(".recent-row")).toHaveLength(12);
  expect(q(".board-more")).toBeNull();
});

it("says so when the project has no conversations", async () => {
  await page([]);
  expect(q(".recent-empty")?.textContent).toBe("No conversations yet.");
  expect(q(".recent-list")).toBeNull();
  expect(q("h2")?.textContent).toBe("Conversations in alpha ");
});

it("dates each row, with the full time on hover, and names the project only where asked", async () => {
  const list = [...chats(1), ...chats(1, "/work/beta").map((c) => ({ ...c, id: "b0" }))];
  await act(async () =>
    root.render(<RecentChats chats={list} projectOf={projectOf} showProject disabled={false} onOpen={() => {}} />),
  );
  const rows = all(".recent-row");
  expect(rows.map((r) => r.querySelector("b")?.textContent)).toEqual(["alpha", "beta"]);
  expect(rows[0].querySelector("small")?.textContent).toBe("1h");
  expect(rows[0].querySelector("small")?.getAttribute("title")).toBe(new Date(list[0].activity).toLocaleString());
  await act(async () =>
    root.render(<RecentChats chats={list} projectOf={projectOf} showProject={false} disabled={false} onOpen={() => {}} />),
  );
  expect(all(".recent-row b")).toHaveLength(0);
  expect(all(".recent-row .project-badge")).toHaveLength(0);
});
