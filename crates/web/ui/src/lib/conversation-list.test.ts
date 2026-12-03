import { expect, it } from "vitest";
import type { Chat } from "./chat";
import { applyListChange } from "./conversation-list";

const chat = (id: string, activity: number, title = id): Chat =>
  ({ id, title, activity, model: "m", revision: 0n, cwd: "/p" });

it("adds, replaces and removes rows and keeps the most recent first", () => {
  const list = [chat("a", 3), chat("b", 2), chat("c", 1)];
  expect(applyListChange(list, [chat("c", 4, "c again"), chat("d", 0)], ["b"])).toEqual([
    chat("c", 4, "c again"), chat("a", 3), chat("d", 0),
  ]);
});

it("puts a changed row before an unchanged one with the same activity", () => {
  expect(applyListChange([chat("a", 1), chat("b", 1)], [chat("b", 1, "renamed")], []).map((c) => c.title))
    .toEqual(["renamed", "a"]);
});
