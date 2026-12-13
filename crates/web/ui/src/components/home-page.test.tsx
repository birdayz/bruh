// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { Chat } from "@/lib/chat";
import { toProjects } from "@/lib/projects";
import { HomePage, ProjectHero } from "./home-page";

// The host's panels read the server; the page around them is under test.
vi.mock("./home-status", () => ({ HomeStatus: () => <section aria-label="Host status" /> }));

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

const chat = (id: string, cwd: string, activity: number): Chat => ({
  id,
  title: `Chat ${id}`,
  model: "mock",
  activity,
  revision: 1n,
  cwd,
});
const now = Date.now();
const chats = [chat("a1", "/work/alpha", now - 60_000), chat("a2", "/work/alpha", now - 3_600_000), chat("b1", "/work/beta", now - 7_200_000)];

function props(overrides: Partial<Parameters<typeof HomePage>[0]> = {}): Parameters<typeof HomePage>[0] {
  return {
    inert: false,
    sidebar: true,
    cwd: "/home/demo/projects/bruh",
    mcp: [],
    projects: toProjects(chats, "/home/demo/projects/bruh"),
    disabled: false,
    onSelectProject: vi.fn(),
    onStar: vi.fn(),
    onNewChat: vi.fn(),
    onOpen: vi.fn(),
    error: null,
    onDismissError: vi.fn(),
    ...overrides,
  };
}
async function render(p = props()) {
  await act(async () => root.render(<HomePage {...p} />));
  return p;
}
const q = <T extends Element = HTMLElement>(selector: string) => container.querySelector<T>(selector);
const all = <T extends Element = HTMLElement>(selector: string) => [...container.querySelectorAll<T>(selector)];

it("names the workspace and where it is, with the landscape as decoration", async () => {
  await render();
  expect(q("h1")?.textContent).toBe("Workspace");
  const path = q(".hero-path")!;
  expect(path.getAttribute("title")).toBe("/home/demo/projects/bruh");
  expect(q(".hero-path-dir")?.textContent).toBe("/home/demo/projects/");
  expect(q(".hero-path-leaf")?.textContent).toBe("bruh");
  const art = q("svg.landscape")!;
  expect(art.getAttribute("aria-hidden")).toBe("true");
  expect(art.querySelectorAll("path").length).toBeGreaterThan(0);
});

it("shows the projects before the host's panels", async () => {
  await render();
  const heading = q('h2.home-heading')!;
  expect(heading.textContent).toContain("Your projects");
  const projects = heading.closest("section")!;
  const status = q('[aria-label="Host status"]')!;
  expect(!!(projects.compareDocumentPosition(status) & Node.DOCUMENT_POSITION_FOLLOWING)).toBe(true);
  expect(projects.getAttribute("aria-labelledby")).toBe(heading.id);
});

it("starts a conversation from a project's head and picks up its latest from the row below", async () => {
  const p = await render();
  const tiles = all(".board-tile");
  expect(tiles.map((t) => t.querySelector("strong")?.textContent)).toEqual(["alpha", "beta", "bruh"]);
  const alpha = tiles[0];
  expect(alpha.querySelector(".board-name small")?.textContent).toBe("2 conversations");
  const head = alpha.querySelector<HTMLButtonElement>(".board-head")!;
  expect(head.getAttribute("aria-label")).toBe("New conversation in alpha");
  expect(head.title).toBe("/work/alpha");
  const latest = alpha.querySelector<HTMLButtonElement>(".board-latest")!;
  expect(latest.getAttribute("aria-label")).toBe("Resume Chat a1");
  expect(latest.textContent).toContain("Chat a1");
  expect(latest.querySelector("small")?.textContent).toBe("1m");
  await act(async () => head.click());
  expect(p.onSelectProject).toHaveBeenCalledOnce();
  expect(p.onSelectProject).toHaveBeenCalledWith("/work/alpha");
  expect(p.onOpen).not.toHaveBeenCalled();
  await act(async () => latest.click());
  expect(p.onOpen).toHaveBeenCalledOnce();
  expect(p.onOpen).toHaveBeenCalledWith("a1");
  expect(p.onSelectProject).toHaveBeenCalledOnce();
});

it("has nothing to resume in a project without conversations", async () => {
  await render();
  const bruh = all(".board-tile").find((t) => t.querySelector("strong")?.textContent === "bruh")!;
  expect(bruh.querySelector(".board-name small")?.textContent).toBe("No conversations yet");
  expect(bruh.querySelector(".board-latest")).toBeNull();
  expect(bruh.querySelector(".board-head")).not.toBeNull();
});

it("disables the projects while a conversation is being started", async () => {
  await render(props({ disabled: true }));
  expect(all<HTMLButtonElement>(".board-head, .board-latest").every((b) => b.disabled)).toBe(true);
});

const many = (n: number) =>
  toProjects(
    Array.from({ length: n }, (_, i) => chat(`c${i}`, `/work/project-${String(i).padStart(2, "0")}`, now - i * 60_000)),
    "/work/project-00",
  );

it("stars a project from its card, and shows the starred first", async () => {
  const p = await render();
  const beta = all(".board-tile")[1];
  const star = beta.querySelector<HTMLButtonElement>(".board-star")!;
  expect(star.getAttribute("aria-label")).toBe("Star beta");
  expect(star.getAttribute("aria-pressed")).toBe("false");
  await act(async () => star.click());
  expect(p.onStar).toHaveBeenCalledWith("/work/beta");
  expect(p.onSelectProject).not.toHaveBeenCalled();
  await render(props({ projects: toProjects(chats, "/home/alex/projects/bruh", new Set(["/work/beta"])) }));
  const tiles = all(".board-tile");
  expect(tiles.map((t) => t.querySelector("strong")?.textContent)).toEqual(["beta", "alpha", "bruh"]);
  expect(tiles[0].querySelector(".board-star")?.getAttribute("aria-pressed")).toBe("true");
  // Starring is this browser's own: it works while a conversation starts.
  await render(props({ disabled: true }));
  expect(q<HTMLButtonElement>(".board-star")!.disabled).toBe(false);
});

it("shows every starred project before the list folds", async () => {
  const starred = new Set(Array.from({ length: 8 }, (_, i) => `/work/project-${String(i + 2).padStart(2, "0")}`));
  const projects = toProjects(
    Array.from({ length: 14 }, (_, i) => chat(`c${i}`, `/work/project-${String(i).padStart(2, "0")}`, now - i * 60_000)),
    "/work/project-00",
    starred,
  );
  await render(props({ projects }));
  expect(all(".board-tile")).toHaveLength(8);
  expect(all('.board-star[aria-pressed="true"]')).toHaveLength(8);
  expect(q(".board-more")?.textContent).toBe("Show all 14 projects");
});

it("offers a project's star on its page, when given one", async () => {
  const onStar = vi.fn();
  const alpha = toProjects(chats, "")[0];
  await act(async () => root.render(<ProjectHero project={alpha} starred onStar={onStar} />));
  const star = q<HTMLButtonElement>(".hero-star")!;
  expect(star.getAttribute("aria-pressed")).toBe("true");
  await act(async () => star.click());
  expect(onStar).toHaveBeenCalledWith("/work/alpha");
  await act(async () => root.render(<ProjectHero project={alpha} />));
  expect(q(".hero-star")).toBeNull();
});

it("shows six projects of a long list and reaches the rest on request", async () => {
  await render(props({ projects: many(12) }));
  expect(all(".board-tile")).toHaveLength(6);
  expect(q(".home-heading span")?.textContent).toBe("12");
  const more = q<HTMLButtonElement>(".board-more")!;
  expect(more.textContent).toBe("Show all 12 projects");
  expect(more.getAttribute("aria-expanded")).toBe("false");
  await act(async () => more.click());
  expect(all(".board-tile")).toHaveLength(12);
  expect(more.textContent).toBe("Show fewer projects");
  expect(more.getAttribute("aria-expanded")).toBe("true");
  await act(async () => more.click());
  expect(all(".board-tile")).toHaveLength(6);
});

it("does not fold a list only a project or two longer than the first six", async () => {
  await render(props({ projects: many(8) }));
  expect(all(".board-tile")).toHaveLength(8);
  expect(q(".board-more")).toBeNull();
});

it("offers a new conversation in the top bar only while the sidebar is hidden", async () => {
  await render(props({ sidebar: true }));
  expect(q(".home-new-chat")).toBeNull();
  expect(q('[aria-label="Open sidebar"]')).toBeNull();
  await act(async () => root.unmount());
  root = createRoot(container);
  const p = await render(props({ sidebar: false }));
  const button = q<HTMLButtonElement>(".home-new-chat")!;
  expect(button.textContent).toBe("New conversation");
  await act(async () => button.click());
  expect(p.onNewChat).toHaveBeenCalledOnce();
  // The sidebar's toggle is the app bar's, not the page's.
  expect(q('[aria-label="Open sidebar"]')).toBeNull();
});

it("puts its heading in the app bar when given one", async () => {
  const bar = document.createElement("div");
  document.body.append(bar);
  await render(props({ bar }));
  expect(bar.querySelector(".topbar .topbar-title")?.textContent).toBe("Home");
  expect(container.querySelector(".topbar")).toBeNull();
  await act(async () => root.unmount());
  root = createRoot(container);
  bar.remove();
});

it("says which project the new conversation starts in, and can be disabled", async () => {
  await render(props({ sidebar: false, chosen: { name: "alpha" }, disabled: true }));
  const button = q<HTMLButtonElement>(".home-new-chat")!;
  expect(button.textContent).toBe("New conversation in alpha");
  expect(button.disabled).toBe(true);
});

it.each([true, false])("keeps theme controls out of the home header (sidebar: %s)", async (sidebar) => {
  await render(props({ sidebar }));
  expect(q(".topbar")).not.toBeNull();
  expect(q('.topbar [aria-label*="theme"]')).toBeNull();
});

it("shows why the last thing failed, and lets it go", async () => {
  const p = await render(props({ error: "anthropic: not signed in" }));
  expect(q('[role="alert"]')?.textContent).toContain("anthropic: not signed in");
  await act(async () => q<HTMLButtonElement>('[aria-label="Dismiss error"]')!.click());
  expect(p.onDismissError).toHaveBeenCalledOnce();
});

it("keeps a path's folder name whole while its parents are the ones that give way", async () => {
  const project = toProjects([], "/srv/very/deep/tree/of/folders/app")[0];
  await act(async () => root.render(<ProjectHero project={project} />));
  expect(q(".hero-eyebrow")).toBeNull();
  expect(q("h1")?.textContent).toBe("app");
  expect(q(".hero-path-dir")?.textContent).toBe("/srv/very/deep/tree/of/folders/");
  expect(q(".hero-path-leaf")?.textContent).toBe("app");
  expect(q(".project-hero .project-badge.large")).not.toBeNull();
});

it("shows a root directory as it is, and nothing for an unknown one", async () => {
  await render(props({ cwd: "/", projects: [] }));
  expect(q(".hero-path-leaf")?.textContent).toBe("/");
  await act(async () => root.unmount());
  root = createRoot(container);
  await render(props({ cwd: "" }));
  expect(q(".hero-path")).toBeNull();
});
