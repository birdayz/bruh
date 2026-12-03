import { expect, it } from "vitest";
import { formatDuration, sampleCalls, toolSummary } from "./tool-summary";

it("summarizes calls as the terminal UI's call headings do", () => {
  expect(toolSummary("bash", JSON.stringify({ command: "git status\n--short" }))).toBe("git status --short");
  expect(toolSummary("read", JSON.stringify({ path: "src/main.rs", limit: 3 }))).toBe("src/main.rs");
  expect(toolSummary("script", JSON.stringify({ source: "a\nb" }))).toBe("TypeScript · 2 lines");
  expect(toolSummary("tasks", JSON.stringify({ action: "collect", id: "x:2" }))).toBe("collect x:2");
  expect(toolSummary("calendar.get_holidays", JSON.stringify({ start_date: "2026-10-16", note: "two words", n: 7, list: [1] })))
    .toBe('start_date=2026-10-16 note="two words" n=7 list=[1]');
  expect(toolSummary("demo.get_status", "{}")).toBe("");
  expect(toolSummary("x", "{broken")).toBe("{broken");
});

it("formats durations and samples long call lists", () => {
  expect([340, 2100, 63_000].map(formatDuration)).toEqual(["340ms", "2.1s", "1m03s"]);
  const failed = Array.from({ length: 20 }, (_, i) => i === 9 || i === 15 || i === 17);
  expect(sampleCalls(failed, 4, 2)).toEqual([0, 1, 9, 15]);
  expect(sampleCalls([false, false], 8, 3)).toEqual([0, 1]);
});
