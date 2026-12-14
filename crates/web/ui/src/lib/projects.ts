import {
  Anchor,
  Atom,
  BookOpen,
  Bot,
  Camera,
  Circle,
  Clover,
  Cloud,
  Cpu,
  Crown,
  Database,
  Diamond,
  Feather,
  FlaskConical,
  Flame,
  Gamepad2,
  Gem,
  Globe,
  Heart,
  Hexagon,
  House,
  Leaf,
  Mountain,
  Music,
  Orbit,
  Plug,
  Puzzle,
  Rocket,
  Server,
  Shell,
  Snowflake,
  Sprout,
  Square,
  Star,
  TreePalm,
  Triangle,
  Users,
  Wrench,
  Zap,
  type LucideIcon,
} from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import type { Chat } from "./chat";

/**
 * A project is the directory conversations work in. Each gets a colour and a
 * shape of its own, derived from its name, so it looks the same everywhere
 * and on every visit: something to find at a glance rather than to read.
 */
export type Project = {
  cwd: string;
  name: string;
  /** Its colour: an index into the palette. */
  color: number;
  icon: LucideIcon;
  /** Its conversations, most recent first. */
  chats: Chat[];
  /** Unix ms of its latest conversation; 0 when it has none. */
  activity: number;
  /** Starred: listed before the others, in the sidebar and on the home page. */
  starred: boolean;
};

/** An OKLCH colour. */
type Colour = { l: number; c: number; h: number };

/** Twelve colours apart in lightness as well as hue, so that even
 * neighbours on the colour wheel do not pass for each other. */
const PALETTE: Colour[] = [
  { l: 0.58, c: 0.19, h: 27 }, // red
  { l: 0.72, c: 0.16, h: 55 }, // orange
  { l: 0.84, c: 0.15, h: 92 }, // yellow
  { l: 0.6, c: 0.16, h: 145 }, // green
  { l: 0.55, c: 0.1, h: 195 }, // teal
  { l: 0.74, c: 0.12, h: 228 }, // sky
  { l: 0.5, c: 0.19, h: 264 }, // blue
  { l: 0.52, c: 0.2, h: 302 }, // violet
  { l: 0.63, c: 0.22, h: 350 }, // magenta
  { l: 0.47, c: 0.07, h: 50 }, // brown
  { l: 0.83, c: 0.17, h: 128 }, // lime
  { l: 0.82, c: 0.08, h: 340 }, // rose
];

/** Explicit project colours take priority over automatic allocation. */
const PREFERRED_COLORS = new Map<string, number>([
  ["gaming", 7], // violet
  ["family", 8], // magenta
]);

/** What a name says it is about, first match wins. Short keys match a whole
 * word of the name; longer ones anywhere in it. */
const HINTS: [string[], LucideIcon][] = [
  [["home"], House],
  [["mcp"], Plug],
  [["db", "sql", "sqlite", "postgres", "redis", "mongo", "database"], Database],
  [["iot", "arduino", "firmware", "embedded"], Cpu],
  [["game", "games", "gaming"], Gamepad2],
  [["ai", "llm", "gpt", "bot", "agent", "claude", "codex", "bruh"], Bot],
  [["web", "www", "site", "frontend"], Globe],
  [["infra", "server", "deploy", "k8s", "kube", "cloud", "terraform", "ops"], Server],
  [["team", "people", "community", "crm"], Users],
  [["holiday", "vacation", "travel", "trip"], TreePalm],
  [["photo", "image", "video", "media", "picture"], Camera],
  [["music", "audio", "sound"], Music],
  [["doc", "docs", "notes", "wiki", "book", "blog"], BookOpen],
  [["test", "probe", "bench", "stress", "experiment", "lab"], FlaskConical],
  [["dotfiles", "config", "setup", "tools"], Wrench],
];

/** Plain shapes for names that say nothing a hint knows. */
const SHAPES: LucideIcon[] = [
  Hexagon,
  Triangle,
  Diamond,
  Star,
  Circle,
  Square,
  Heart,
  Cloud,
  Zap,
  Flame,
  Leaf,
  Rocket,
  Anchor,
  Feather,
  Crown,
  Mountain,
  Shell,
  Snowflake,
  Gem,
  Clover,
  Puzzle,
  Sprout,
  Orbit,
  Atom,
];

function hash(text: string): number {
  let h = 0x811c9dc5;
  for (const c of text) {
    h ^= c.codePointAt(0)!;
    h = Math.imul(h, 0x01000193) >>> 0;
  }
  return h;
}

const HOME = /^(\/home\/[^/]+|\/Users\/[^/]+|\/root)\/?$/;

function base(cwd: string): string {
  if (HOME.test(cwd)) return "home";
  return cwd.split("/").filter(Boolean).at(-1) ?? (cwd || "workspace");
}

function iconFor(name: string): LucideIcon {
  const words = name.toLowerCase().split(/[^a-z0-9]+/).filter(Boolean);
  for (const [keys, icon] of HINTS)
    if (
      keys.some((key) =>
        key.length <= 3
          ? words.includes(key)
          : words.some((word) => word.includes(key)),
      )
    )
      return icon;
  return SHAPES[(hash(name) >>> 7) % SHAPES.length];
}

/** How a directory looks: its name, colour and shape. */
export function describe(cwd: string, name = base(cwd)) {
  return {
    cwd,
    name,
    color: PREFERRED_COLORS.get(name) ?? hash(name) % PALETTE.length,
    icon: iconFor(name),
  };
}

/** How far apart two palette colours look: their distance in OKLab. */
function apart(a: number, b: number): number {
  const [x, y] = [PALETTE[a], PALETTE[b]];
  const rad = Math.PI / 180;
  return Math.hypot(
    x.l - y.l,
    x.c * Math.cos(x.h * rad) - y.c * Math.cos(y.h * rad),
    x.c * Math.sin(x.h * rad) - y.c * Math.sin(y.h * rad),
  );
}

/**
 * The projects of these conversations, and always the server's own
 * directory. The starred ones first, then by how many conversations each
 * has, so the busy ones lead and the order holds still from one day to the
 * next.
 *
 * Preferred colours are reserved first. Others take their name's colour
 * unless it is like one already taken; then the free colour least like those
 * taken. The first twelve never share a colour. Colours are given in the
 * busiest-first order, before the starred move up: starring a project never
 * repaints one.
 */
export function toProjects(
  chats: Chat[],
  home: string,
  starred: ReadonlySet<string> = new Set(),
): Project[] {
  const groups = new Map<string, Chat[]>();
  if (home) groups.set(home, []);
  for (const chat of chats) {
    const cwd = chat.cwd || home;
    if (!groups.has(cwd)) groups.set(cwd, []);
    groups.get(cwd)!.push(chat);
  }
  // The last part of the path names a project unless two share it.
  const seen = new Map<string, number>();
  for (const cwd of groups.keys())
    seen.set(base(cwd), (seen.get(base(cwd)) ?? 0) + 1);
  const projects = [...groups.entries()]
    .map(([cwd, list]) => {
      const short = base(cwd);
      const name =
        (seen.get(short) ?? 0) > 1 && short !== "home"
          ? cwd.split("/").filter(Boolean).slice(-2).join("/")
          : short;
      const sorted = [...list].sort((a, b) => b.activity - a.activity);
      return {
        ...describe(cwd, name),
        chats: sorted,
        activity: sorted[0]?.activity ?? 0,
        starred: starred.has(cwd),
      };
    })
    .sort(
      (a, b) => b.chats.length - a.chats.length || a.name.localeCompare(b.name),
    );
  const distinct = projects.slice(0, PALETTE.length);
  const taken = distinct
    .filter((project) => PREFERRED_COLORS.has(project.name))
    .map((project) => project.color);
  const room = (color: number) =>
    Math.min(Infinity, ...taken.map((other) => apart(color, other)));
  for (const project of distinct) {
    if (PREFERRED_COLORS.has(project.name)) continue;
    if (room(project.color) < LIKE) {
      const free = [...PALETTE.keys()].filter((color) => !taken.includes(color));
      project.color = free.reduce((best, color) =>
        room(color) > room(best) ? color : best,
      );
    }
    taken.push(project.color);
  }
  // A stable sort: the starred keep their order among themselves, and so do the rest.
  return projects.sort((a, b) => Number(b.starred) - Number(a.starred));
}

const STARRED = "bruh-starred-projects";
const PINNED = "bruh-pinned-chats";

function readSet(key: string): Set<string> {
  try {
    const list: unknown = JSON.parse(localStorage.getItem(key) ?? "[]");
    return new Set(
      Array.isArray(list) ? list.filter((item): item is string => typeof item === "string") : [],
    );
  } catch {
    return new Set();
  }
}

/** A set of strings kept in local storage under `key`, and a toggle for one. */
function useStoredSet(key: string): [ReadonlySet<string>, (item: string) => void] {
  const [set, setSet] = useState(() => readSet(key));
  useEffect(() => {
    const changed = (e: StorageEvent) => {
      if (e.key === key || e.key === null) setSet(readSet(key));
    };
    window.addEventListener("storage", changed);
    return () => window.removeEventListener("storage", changed);
  }, [key]);
  const toggle = useCallback((item: string) => {
    setSet((old) => {
      const next = new Set(old);
      if (!next.delete(item)) next.add(item);
      return next;
    });
  }, []);
  useEffect(() => {
    if (set.size) localStorage.setItem(key, JSON.stringify([...set]));
    else localStorage.removeItem(key);
  }, [key, set]);
  return [set, toggle];
}

/**
 * The starred projects, by directory, and a toggle for one. Kept in this
 * browser, like its other choices, and the same in each of its tabs.
 */
export function useStarredProjects(): [ReadonlySet<string>, (cwd: string) => void] {
  return useStoredSet(STARRED);
}

/**
 * The pinned conversations, by ID, and a toggle for one. Like the stars, this
 * browser's choice, the same in each of its tabs.
 */
export function usePinnedChats(): [ReadonlySet<string>, (id: string) => void] {
  return useStoredSet(PINNED);
}

/** The pinned first; a stable sort, so each part keeps its order. */
export function pinnedFirst(chats: Chat[], pinned: ReadonlySet<string>): Chat[] {
  if (!pinned.size) return chats;
  return [...chats].sort((a, b) => Number(pinned.has(b.id)) - Number(pinned.has(a.id)));
}

/** Closer than this in OKLab, two colours are easy to mistake. */
const LIKE = 0.16;

/** The CSS variables a project's colours are computed from. */
export function colorStyle(color: number): React.CSSProperties {
  const { l, c, h } = PALETTE[color % PALETTE.length];
  return {
    "--hue": h,
    "--l": l,
    "--c": c,
    // Dark ink on light colours, white on the rest.
    "--on": l > 0.68 ? `oklch(0.24 0.05 ${h})` : "#fff",
  } as React.CSSProperties;
}

/**
 * Constructing an `Intl.DateTimeFormat` costs far more than formatting with
 * one, and the conversation list formats a date for every older row.
 */
let shortDate: Intl.DateTimeFormat | undefined;

/** "now", "5m", "3h", "2d", or a date. */
export function ago(ms: number, now = Date.now()): string {
  if (!ms) return "";
  const minutes = Math.max(0, Math.floor((now - ms) / 60000));
  if (minutes < 1) return "now";
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h`;
  const days = Math.floor(hours / 24);
  if (days < 7) return `${days}d`;
  shortDate ??= new Intl.DateTimeFormat(undefined, {
    month: "short",
    day: "numeric",
  });
  return shortDate.format(new Date(ms));
}

/** Which heading of the conversation list a time falls under. */
export function period(ms: number, now = new Date()): string {
  const day = new Date(now.getFullYear(), now.getMonth(), now.getDate());
  const start = day.getTime();
  if (ms >= start) return "Today";
  if (ms >= start - 86400000) return "Yesterday";
  if (ms >= start - 6 * 86400000) return "This week";
  if (ms >= start - 29 * 86400000) return "This month";
  return "Older";
}
