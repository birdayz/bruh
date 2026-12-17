// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create, type MessageInitShape } from "@bufbuild/protobuf";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { EntrySchema } from "@/gen/bruh/web/v1/web_pb";
import {
  ScheduleSchema, Schedule_Action as Action, Schedule_Field as Field, Schedule_State as State, Schedule_Target_Kind as Kind,
} from "@/gen/bruh/web/v1/effects_pb";
import { blocksOf, packEffect } from "@/lib/chat";
import { TranscriptBlock } from "./transcript";
import { ScheduleCard } from "./schedule-card";

let root: Root;
let el: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.useFakeTimers({ toFake: ["Date"] });
  vi.setSystemTime(new Date("2027-01-19T12:00:00Z"));
  el = document.createElement("div");
  document.body.append(el);
  root = createRoot(el);
});
afterEach(async () => {
  await act(async () => root.unmount());
  el.remove();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

const hour = 3_600_000;
const noon = Date.parse("2027-01-19T12:00:00Z");
const base: MessageInitShape<typeof ScheduleSchema> = {
  id: "j1", name: "Hourly build check", message: "Check the build.", state: State.ACTIVE,
  timing: { case: "cron", value: { expression: "0 * * * *", timezone: "UTC" } }, target: { kind: Kind.NEW },
};
const scheduleOf = (init: MessageInitShape<typeof ScheduleSchema>) =>
  create(ScheduleSchema, { ...base, ...init } as MessageInitShape<typeof ScheduleSchema>);
const show = (init: MessageInitShape<typeof ScheduleSchema>) => act(async () => root.render(<ScheduleCard schedule={scheduleOf(init)} />));
const row = (name: string) => [...el.querySelectorAll(".schedule-card-facts > div")].find((d) => d.querySelector("dt")?.textContent === name)!;
const fact = (name: string) => row(name).querySelector("dd")!;

it("shows a script's schedules under it, from its effects", async () => {
  const source = "await schedule.create({...})";
  const [block] = blocksOf([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "s", name: "script", args: JSON.stringify({ source }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "s", output: "{}", presentationJson: JSON.stringify({
      kind: "code_execution", language: "typescript", source, calls: [],
    }), effects: [packEffect(scheduleOf({ action: Action.CREATED })), packEffect(scheduleOf({ action: Action.DELETED, name: "Old" }))] } } }),
  ], 0).blocks;
  await act(async () => root.render(<TranscriptBlock block={block} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
  const cards = [...el.querySelectorAll(".tool-schedules .schedule-card")];
  expect(cards.map((c) => c.getAttribute("aria-label"))).toEqual(["Scheduled: Hourly build check", "Deleted schedule: Old"]);
});

it("says when a recurring schedule runs, where its message goes, and when it runs next", async () => {
  await show({ action: Action.CREATED, nextAt: timestampFromMs(noon + hour), upcoming: [2, 3].map((n) => timestampFromMs(noon + n * hour)) });
  expect(el.querySelector(".schedule-card")?.getAttribute("data-action")).toBe("created");
  expect(fact("When").textContent).toContain("Every hour");
  expect(fact("When").querySelector("code")?.textContent).toBe("0 * * * *");
  expect(fact("To").textContent).toBe("A new conversation each run");
  expect(el.querySelector(".schedule-card-message")?.textContent).toBe("Check the build.");
  const next = el.querySelector(".schedule-card-next")!;
  expect(next.querySelector("time")?.getAttribute("dateTime")).toBe("2027-01-19T13:00:00.000Z");
  expect(next.textContent).toContain("in 1 hour");
  expect(next.querySelector(".schedule-card-then")?.textContent).toMatch(/^then \d\d:00, \d\d:00$/);
});

it("shows an expression it cannot say in words as the expression", async () => {
  await show({ action: Action.CREATED, timing: { case: "cron", value: { expression: "0 9-17 * * *", timezone: "UTC" } } });
  expect(fact("When").textContent).toContain("Cron 0 9-17 * * *");
});

it("says a one-off's time and its target conversation", async () => {
  await show({ action: Action.CREATED, timing: { case: "at", value: "2027-01-19T14:30:00+01:00" }, target: { kind: Kind.THIS } });
  expect(fact("When").textContent).toMatch(/^Once, /);
  expect(fact("When").querySelector("code")).toBeNull();
  expect(fact("To").textContent).toBe("This conversation");
  await show({ action: Action.CREATED, target: { kind: Kind.SESSION, sessionId: "s0123456789ab" } });
  expect(fact("To").textContent).toBe("Conversation s0123456789ab");
});

it("marks what an update changed in place", async () => {
  await show({ action: Action.UPDATED, changed: [Field.TIMING, Field.MESSAGE] });
  expect(row("When").hasAttribute("data-changed")).toBe(true);
  expect(row("To").hasAttribute("data-changed")).toBe(false);
  expect(el.querySelector(".schedule-card-message")?.hasAttribute("data-changed")).toBe(true);
  expect(el.querySelector(".schedule-card-footer")?.textContent).toBe("Changed timing and message");
});

it("shows a paused schedule without a next run, and a deleted one as gone", async () => {
  await show({ action: Action.PAUSED, state: State.PAUSED });
  expect(el.querySelector(".schedule-card-state")?.textContent).toBe("Paused");
  expect(el.querySelector(".schedule-card-next")).toBeNull();
  await show({ action: Action.DELETED, nextAt: timestampFromMs(noon + hour) });
  expect(el.querySelector(".schedule-card")?.getAttribute("data-action")).toBe("deleted");
  expect(el.querySelector(".schedule-card-next")).toBeNull();
  expect(el.querySelector(".schedule-card-footer")?.textContent).toContain("No further runs");
});

it("names an action this build does not know plainly, and folds a long message", async () => {
  await show({ action: 99 as Action, message: "line one\nline two\nline three" });
  expect(el.querySelector(".schedule-card-verb")?.textContent).toBe("Schedule");
  const toggle = el.querySelector<HTMLButtonElement>(".schedule-card-more")!;
  expect(toggle.textContent).toBe("Show full message");
  await act(async () => toggle.click());
  expect(el.querySelector(".schedule-card-message")?.hasAttribute("data-full")).toBe(true);
});
