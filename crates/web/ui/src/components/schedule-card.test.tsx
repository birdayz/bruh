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
const meta = () => el.querySelector(".schedule-card-meta")!.textContent;
const label = () => el.querySelector(".schedule-card-label")?.textContent;
const open = () => act(async () => el.querySelector<HTMLElement>(".schedule-card-header")!.click());

it("shows a script's schedules under it, from its effects", async () => {
  const source = "await schedule.create({...})";
  const [block] = blocksOf([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "s", name: "script", args: JSON.stringify({ source }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "s", output: "{}", presentationJson: JSON.stringify({
      kind: "code_execution", language: "typescript", source, calls: [],
    }), effects: [packEffect(scheduleOf({ action: Action.CREATED })), packEffect(scheduleOf({ action: Action.DELETED, name: "Old" }))] } } }),
  ], 0).blocks;
  await act(async () => root.render(<TranscriptBlock block={block} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
  const cards = [...el.querySelectorAll(".tool-schedules .schedule-card .schedule-card-header")];
  expect(cards.map((c) => c.getAttribute("aria-label"))).toEqual(["Schedule created: Hourly build check", "Schedule deleted: Old"]);
});

it("says it is a schedule, what happened, the cron, the next run and where, the rest inside", async () => {
  await show({ action: Action.CREATED, nextAt: timestampFromMs(noon + hour), upcoming: [2, 3].map((n) => timestampFromMs(noon + n * hour)) });
  expect(el.querySelector(".schedule-card")?.getAttribute("data-action")).toBe("created");
  expect(label()).toBe("Schedule created");
  expect(meta()).toBe("0 * * * * UTCnext in 1 hr.→ new chat");
  expect(el.querySelector(".schedule-card-timing")?.getAttribute("title")).toBe("Every hour");
  expect(el.querySelector(".schedule-card-meta time")?.getAttribute("dateTime")).toBe("2027-01-19T13:00:00.000Z");
  expect(el.querySelector(".schedule-card-message")).toBeNull();
  await open();
  expect(el.querySelector(".schedule-card-message")?.textContent).toBe("Check the build.");
  expect(el.querySelector(".schedule-card-runs")?.textContent?.split(" · ")).toHaveLength(2);
});

it("says a one-off's time and its target", async () => {
  await show({ action: Action.CREATED, timing: { case: "at", value: "2027-01-19T14:30:00+01:00" }, target: { kind: Kind.THIS } });
  expect(el.querySelector(".schedule-card-timing")?.textContent).toMatch(/^at /);
  expect(meta()).toContain("→ this chat");
  await show({ action: Action.CREATED, target: { kind: Kind.SESSION, sessionId: "s0123456789ab" } });
  expect(meta()).toContain("→ s0123456789ab");
});

it("says what each changed field was and is", async () => {
  await show({
    action: Action.UPDATED, changed: [Field.TIMING, Field.TARGET, Field.MESSAGE],
    timing: { case: "cron", value: { expression: "*/15 * * * *", timezone: "UTC" } }, target: { kind: Kind.THIS }, message: "New text.",
    previous: { name: "Hourly build check", timing: { case: "cron", value: { expression: "0 * * * *", timezone: "UTC" } }, target: { kind: Kind.NEW }, message: "Old text." },
  });
  expect(label()).toBe("Schedule changed");
  const rows = [...el.querySelectorAll(".schedule-card-diff li")].map((li) => [...li.children].map((c) => c.textContent));
  expect(rows).toEqual([
    ["cron", "0 * * * *", "→", "*/15 * * * * UTC"],
    ["target", "new chat", "→", "this chat"],
    ["message", "changed (see below)"],
  ]);
  // Changed facts are said in the diff, not twice.
  expect(meta()).toBe("");
  await open();
  expect([...el.querySelectorAll(".schedule-card-message")].map((p) => p.textContent)).toEqual(["Old text.", "New text."]);
});

it("a paused or deleted schedule has no next run", async () => {
  await show({ action: Action.PAUSED, state: State.PAUSED });
  expect(label()).toBe("Schedule paused");
  expect(el.querySelector(".schedule-card-meta time")).toBeNull();
  await show({ action: Action.DELETED, nextAt: timestampFromMs(noon + hour) });
  expect(el.querySelector(".schedule-card")?.getAttribute("data-action")).toBe("deleted");
  expect(el.querySelector(".schedule-card-meta time")).toBeNull();
});

it("names an action this build does not know plainly", async () => {
  await show({ action: 99 as Action });
  expect(label()).toBe("Schedule");
});
