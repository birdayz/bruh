import { Bot, Database, Gamepad2, House, Plug } from "lucide-react";
import { expect, it } from "vitest";
import type { Chat } from "./chat";
import { ago, describe, period, toProjects } from "./projects";

const chat = (cwd: string, activity: number): Chat => ({
  id: `${cwd}-${activity}`,
  title: "t",
  model: "m",
  activity,
  revision: 0n,
  cwd,
});

it("groups conversations by directory, busiest first, and always has the server's", () => {
  const projects = toProjects(
    [
      chat("/p/bruh", 5),
      chat("/p/demo-db", 9),
      chat("/p/bruh", 7),
      chat("", 3),
    ],
    "/srv/web",
  );
  expect(projects.map((p) => [p.name, p.chats.length, p.activity])).toEqual([
    ["bruh", 2, 7],
    ["demo-db", 1, 9],
    // A conversation without a directory belongs to the server's.
    ["web", 1, 3],
  ]);
  expect(projects[0].chats.map((c) => c.activity)).toEqual([7, 5]);
  expect(toProjects([], "/srv/web").map((p) => p.name)).toEqual(["web"]);
});

it("gives the first twelve projects twelve different colours, stable across calls", () => {
  const names = Array.from({ length: 14 }, (_, i) => `/p/project-${i}`);
  const chats = names.flatMap((cwd, i) =>
    Array.from({ length: 20 - i }, (_, n) => chat(cwd, n)),
  );
  const projects = toProjects(chats, "");
  const hues = projects.slice(0, 12).map((p) => p.color);
  expect(new Set(hues).size).toBe(12);
  expect(toProjects(chats, "").map((p) => p.color)).toEqual(
    projects.map((p) => p.color),
  );
});

it("gives family magenta and gaming violet, whatever their rank", () => {
  // "family" hashes to brown; the preference wins, and no other project
  // within the first twelve takes a reserved colour.
  const names = ["alpha", "beta", "gamma", "delta", "family", "gaming", "epsilon"];
  const chats = names.flatMap((name, i) =>
    Array.from({ length: 20 - i }, (_, n) => chat(`/p/${name}`, n)),
  );
  const projects = toProjects(chats, "");
  const color = (name: string) => projects.find((p) => p.name === name)!.color;
  expect(color("family")).toBe(8);
  expect(color("gaming")).toBe(7);
  expect(describe("/p/family").color).toBe(8);
  expect(new Set(projects.map((p) => p.color)).size).toBe(names.length);
});

it("keeps project order and unique colours whatever the names", () => {
  const names = [
    "home", "tools", "bruh", "bruh-web", "demo-db", "device-demo", "widgets",
    "alpha", "beta", "gamma", "delta", "epsilon",
  ];
  for (const order of [names, [...names].reverse()]) {
    const chats = order.flatMap((name, i) =>
      Array.from({ length: 20 - i }, (_, n) => chat(`/p/${name}`, n)),
    );
    const projects = toProjects(chats, "");
    expect(projects.map((p) => p.name)).toEqual(order);
    expect(new Set(projects.map((p) => p.color)).size).toBe(12);
  }
});

it("names a project by its directory, a shared name by its parent too", () => {
  const projects = toProjects(
    [chat("/home/me", 1), chat("/a/app", 2), chat("/b/app", 3)],
    "",
  );
  expect(projects.map((p) => p.name).sort()).toEqual(["a/app", "b/app", "home"]);
});

it("lists the starred projects first without repainting any", () => {
  const chats = Array.from({ length: 14 }, (_, i) => `/p/project-${i}`).flatMap(
    (cwd, i) => Array.from({ length: 20 - i }, (_, n) => chat(cwd, n)),
  );
  const plain = toProjects(chats, "");
  const starred = toProjects(chats, "", new Set(["/p/project-9", "/p/project-3"]));
  expect(starred.slice(0, 3).map((p) => [p.name, p.starred])).toEqual([
    ["project-3", true],
    ["project-9", true],
    ["project-0", false],
  ]);
  const colors = (list: typeof plain) =>
    Object.fromEntries(list.map((p) => [p.cwd, p.color]));
  expect(colors(starred)).toEqual(colors(plain));
  expect(plain.every((p) => !p.starred)).toBe(true);
});

it("picks a shape that says what a project is about when its name does", () => {
  expect(describe("/home/me").icon).toBe(House);
  expect(describe("/p/demo-db").icon).toBe(Database);
  expect(describe("/p/bruh").icon).toBe(Bot);
  expect(describe("/p/device-demo-mcp").icon).toBe(Plug);
  expect(describe("/p/space-game").icon).toBe(Gamepad2);
  // Short hints match whole words only: "html" is not "ml", "dbg" not "db".
  expect(describe("/p/dbg-tools").icon).not.toBe(Database);
});

it("says how long ago, and under which heading", () => {
  const now = new Date(2026, 9, 7, 12).getTime();
  expect(ago(now - 30_000, now)).toBe("now");
  expect(ago(now - 5 * 60_000, now)).toBe("5m");
  expect(ago(now - 3 * 3_600_000, now)).toBe("3h");
  expect(ago(now - 2 * 86_400_000, now)).toBe("2d");
  const at = new Date(now);
  expect(period(now - 3_600_000, at)).toBe("Today");
  expect(period(now - 86_400_000, at)).toBe("Yesterday");
  expect(period(now - 3 * 86_400_000, at)).toBe("This week");
  expect(period(now - 20 * 86_400_000, at)).toBe("This month");
  expect(period(now - 90 * 86_400_000, at)).toBe("Older");
});
