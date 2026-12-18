// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create, fromJson, type JsonValue, type MessageInitShape } from "@bufbuild/protobuf";
import { timestampFromMs } from "@bufbuild/protobuf/wkt";
import { EntrySchema, ToolResultSchema } from "@/gen/bruh/web/v1/web_pb";
import {
  ScheduleSchema, Schedule_Action as Action, Schedule_Field as Field, Schedule_State as State, Schedule_Target_Kind as Kind,
} from "@/gen/bruh/web/v1/effects_pb";
import { blocksOf, effectsRegistry, packEffect } from "@/lib/chat";
import { CommitSchema } from "@/gen/bruh/web/v1/effects_pb";
import { TranscriptBlock } from "./transcript";
import { ScheduleCard } from "./schedule-card";
// A ToolResult in proto3 JSON, as the host writes it (crates/web's effects tests).
import wire from "./schedule-result.json";

let root: Root;
let el: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.useFakeTimers({ toFake: ["Date"] });
  vi.setSystemTime(new Date("2027-01-19T11:00:00Z"));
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
// 2027-01-19 12:00 UTC is 07:00 in New York: times are said in the schedule's zone.
const noon = Date.parse("2027-01-19T12:00:00Z");
const base: MessageInitShape<typeof ScheduleSchema> = {
  id: "j1", name: "Hourly build check", message: "Check the build.", state: State.ACTIVE,
  timing: { case: "cron", value: { expression: "0 * * * *", timezone: "America/New_York" } }, target: { kind: Kind.NEW },
};
const scheduleOf = (init: MessageInitShape<typeof ScheduleSchema>) =>
  create(ScheduleSchema, { ...base, ...init } as MessageInitShape<typeof ScheduleSchema>);
const show = (init: MessageInitShape<typeof ScheduleSchema>) => act(async () => root.render(<ScheduleCard schedule={scheduleOf(init)} />));
const label = () => el.querySelector(".schedule-card-label")?.textContent;
const summary = () => [...el.querySelector(".schedule-card-summary")!.children].map((c) => c.textContent);
const open = () => act(async () => el.querySelector<HTMLElement>(".schedule-card-header")!.click());
const rows = () => [...el.querySelectorAll(".schedule-card-diff li")].map((li) => [...li.children].map((c) => c.textContent));
const render = (entries: Parameters<typeof blocksOf>[0]) =>
  act(async () => root.render(<TranscriptBlock block={blocksOf(entries, 0).blocks[0]} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));

it("reads the host's wire form: an update from → to, a deletion, and the changes past the limit", async () => {
  const result = fromJson(ToolResultSchema, wire as unknown as JsonValue, { registry: effectsRegistry });
  await render([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "call", name: "script", args: JSON.stringify({ source: "await schedule.update(…)" }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: result } }),
  ]);
  const cards = [...el.querySelectorAll(".tool-schedules .schedule-card")];
  expect(cards.map((c) => c.querySelector(".schedule-card-header")?.getAttribute("aria-label")))
    .toEqual(["Schedule changed: Quarterly", "Schedule deleted: Once"]);
  expect(rows()).toEqual([
    ["cron", "0 * * * * Europe/Berlin", "→", "*/15 * * * * UTC"],
    ["target", "new chat", "→", "this chat"],
    ["name", "Hourly", "→", "Quarterly"],
    ["message", "changed, see below"],
  ]);
  expect(cards[0].querySelector("time")?.getAttribute("dateTime")).toBe("2027-01-15T08:00:00.000Z");
  expect([...cards[1].querySelector(".schedule-card-summary")!.children].map((c) => c.textContent))
    .toEqual(["Schedule deleted", "Once", "at 2099-06-01 12:00 +02:00", "→ s0123456789ab"]);
  expect(el.querySelector(".schedule-card-more")?.textContent).toBe("1 more schedule change not shown");
});

it("says it is a schedule, what happened, the cron, the next run in its zone and where, in one row", async () => {
  await show({ action: Action.CREATED, nextAt: timestampFromMs(noon + hour), upcoming: [2, 3].map((n) => timestampFromMs(noon + n * hour)) });
  expect(el.querySelector(".schedule-card")?.getAttribute("data-action")).toBe("created");
  expect(summary()).toEqual(["Schedule created", "Hourly build check", "0 * * * * America/New_York", "next Tue 19 Jan, 08:00", "→ new chat"]);
  expect(el.querySelector(".schedule-card-timing")?.getAttribute("title")).toBe("Every hour");
  expect(el.querySelector(".schedule-card-message")).toBeNull();
  await open();
  expect(el.querySelector(".schedule-card-message")?.textContent).toBe("Check the build.");
  expect(el.querySelector(".schedule-card-runs")?.textContent).toBe("then Tue 19 Jan, 09:00 · Tue 19 Jan, 10:00");
  expect(el.querySelector(".schedule-card-id")?.textContent).toBe("id j1");
});

it("says a one-off's time as it was given, once, and its target", async () => {
  // Its next run is that time; across midnight in another zone it is not said again.
  await show({ action: Action.CREATED, timing: { case: "at", value: "2027-01-19T00:30:00+02:00" }, nextAt: timestampFromMs(Date.parse("2027-01-19T00:30:00+02:00")) });
  expect(summary()).toEqual(["Schedule created", "Hourly build check", "at 2027-01-19 00:30 +02:00", "→ new chat"]);
  await show({ action: Action.CREATED, timing: { case: "at", value: "2027-01-19T14:30:00+01:00" }, target: { kind: Kind.THIS } });
  expect(summary()).toEqual(["Schedule created", "Hourly build check", "at 2027-01-19 14:30 +01:00", "→ this chat"]);
  await show({ action: Action.CREATED, timing: { case: "at", value: "2027-01-19T14:30:15Z" }, target: { kind: Kind.SESSION, sessionId: "s0123456789ab" } });
  expect(summary()).toEqual(["Schedule created", "Hourly build check", "at 2027-01-19 14:30:15 UTC", "→ s0123456789ab"]);
});

it("a resumed change across zones names both zones, and a rename while paused says paused", async () => {
  await show({
    action: Action.RESUMED, changed: [Field.TIMING], nextAt: timestampFromMs(noon + hour),
    previous: { name: "Hourly build check", timing: { case: "cron", value: { expression: "0 * * * *", timezone: "UTC" } }, target: { kind: Kind.NEW }, message: "Check the build." },
  });
  expect(el.querySelector(".schedule-card")?.getAttribute("data-action")).toBe("resumed");
  expect(label()).toBe("Schedule resumed");
  expect(rows()).toEqual([["cron", "0 * * * * UTC", "→", "0 * * * * America/New_York"]]);
  expect(summary()).toEqual(["Schedule resumed", "Hourly build check", "next Tue 19 Jan, 08:00", "→ new chat"]);
  await show({
    action: Action.UPDATED, state: State.PAUSED, name: "Nightly", changed: [Field.NAME],
    previous: { name: "Hourly build check", timing: base.timing, target: { kind: Kind.NEW }, message: "Check the build." },
  });
  expect(rows()).toEqual([["name", "Hourly build check", "→", "Nightly"]]);
  expect(summary()).toEqual(["Schedule changed", "Nightly", "0 * * * * America/New_York", "→ new chat", "paused"]);
});

it("runs that read alike carry their offsets, and a run in another year its year", async () => {
  // Berlin's clocks go back at 03:00 on 31 October 2027: 02:00 happens twice.
  const twice = [Date.parse("2027-10-31T00:00:00Z"), Date.parse("2027-10-31T01:00:00Z")];
  await show({
    action: Action.CREATED, timing: { case: "cron", value: { expression: "0 * * * *", timezone: "Europe/Berlin" } },
    nextAt: timestampFromMs(twice[0]), upcoming: [timestampFromMs(twice[1])],
  });
  expect(el.querySelector(".schedule-card-next")?.textContent).toBe("next Sun 31 Oct, 02:00 GMT+2");
  await open();
  const run = el.querySelector(".schedule-card-runs time")!;
  expect(run.textContent).toBe("Sun 31 Oct, 02:00 GMT+1");
  expect(run.getAttribute("dateTime")).toBe("2027-10-31T01:00:00.000Z");
  await show({ action: Action.CREATED, nextAt: timestampFromMs(Date.parse("2028-01-03T14:00:00Z")) });
  expect(el.querySelector(".schedule-card-next")?.textContent).toBe("next Mon, 3 Jan 2028, 09:00");
});

it("a field whose old value is unknown is shown as it is, not invented", async () => {
  await show({
    action: Action.UPDATED, changed: [Field.TIMING, Field.TARGET, Field.NAME], name: "New", target: { kind: Kind.THIS },
    previous: { name: "Old", message: "Check the build." },
  });
  expect(rows()).toEqual([["name", "Old", "→", "New"]]);
  expect(summary()).toEqual(["Schedule changed", "New", "0 * * * * America/New_York", "→ this chat"]);
  // An unspecified old target, no old name or message: nothing old is said.
  await show({
    action: Action.UPDATED, changed: [Field.NAME, Field.MESSAGE, Field.TARGET], name: "New", target: { kind: Kind.THIS },
    previous: { target: {} },
  });
  expect(el.querySelector(".schedule-card-diff")).toBeNull();
  expect(summary()).toEqual(["Schedule changed", "New", "0 * * * * America/New_York", "→ this chat"]);
  await open();
  expect(el.querySelectorAll(".schedule-card-message")).toHaveLength(1);
  // Blank old values are unknown too: an empty time, an empty cron, blank text,
  // a session without its id.
  for (const timing of [{ case: "at", value: "" }, { case: "cron", value: { expression: " ", timezone: "UTC" } }] as const) {
    await show({
      action: Action.UPDATED, changed: [Field.TIMING, Field.NAME, Field.TARGET], name: "New",
      previous: { timing, name: "  ", target: { kind: Kind.SESSION } },
    });
    expect(el.querySelector(".schedule-card-diff")).toBeNull();
    expect(summary()).toEqual(["Schedule changed", "New", "0 * * * * America/New_York", "→ new chat"]);
  }
  await show({
    action: Action.UPDATED, changed: [Field.TARGET], target: { kind: Kind.THIS },
    previous: { target: { kind: Kind.SESSION, sessionId: "s0123456789ab" } },
  });
  expect(rows()).toEqual([["target", "s0123456789ab", "→", "this chat"]]);
  // A cron with only its zone blank, a blank old message, a blank session id.
  await show({
    action: Action.UPDATED, changed: [Field.TIMING, Field.MESSAGE, Field.TARGET], message: "New text.", target: { kind: Kind.THIS },
    previous: { timing: { case: "cron", value: { expression: "0 * * * *", timezone: " " } }, message: "  ", target: { kind: Kind.SESSION, sessionId: " " } },
  });
  expect(el.querySelector(".schedule-card-diff")).toBeNull();
  expect(summary()).toEqual(["Schedule changed", "Hourly build check", "0 * * * * America/New_York", "→ this chat"]);
  // Still open from above: the same card, re-rendered.
  expect(el.querySelector(".schedule-card-header")?.getAttribute("data-state")).toBe("open");
  expect([...el.querySelectorAll(".schedule-card-message")].map((p) => p.textContent)).toEqual(["New text."]);
  // A known one-off time is a known old value.
  await show({
    action: Action.UPDATED, changed: [Field.TIMING], timing: { case: "at", value: "2027-01-20T09:00:00+01:00" },
    previous: { timing: { case: "at", value: "2027-01-19T09:00:00+01:00" } },
  });
  expect(rows()).toEqual([["timing", "at 2027-01-19 09:00 +01:00", "→", "at 2027-01-20 09:00 +01:00"]]);
  expect(summary()).toEqual(["Schedule changed", "Hourly build check", "→ new chat"]);
});

it("a renamed one-off says no further runs only when finished", async () => {
  const once = { case: "at", value: "2027-01-19T12:00:00+01:00" } as const;
  const previous = { name: "Remind", timing: once, target: { kind: Kind.NEW }, message: "Check the build." };
  await show({ action: Action.UPDATED, name: "Renamed", timing: once, changed: [Field.NAME], previous, nextAt: timestampFromMs(Date.parse(once.value)) });
  expect(summary()).toEqual(["Schedule changed", "Renamed", "at 2027-01-19 12:00 +01:00", "→ new chat"]);
  await show({ action: Action.UPDATED, name: "Renamed", timing: once, changed: [Field.NAME], previous, state: State.FINISHED });
  expect(summary()).toEqual(["Schedule changed", "Renamed", "at 2027-01-19 12:00 +01:00", "→ new chat", "no further runs"]);
});

it("an update without what it was says the fields as they are", async () => {
  await show({ action: Action.UPDATED, changed: [Field.TIMING, Field.TARGET], target: { kind: Kind.THIS } });
  expect(el.querySelector(".schedule-card-diff")).toBeNull();
  expect(summary()).toEqual(["Schedule changed", "Hourly build check", "0 * * * * America/New_York", "→ this chat"]);
});

it("an update that changed nothing says so", async () => {
  await show({ action: Action.UPDATED });
  expect(label()).toBe("Schedule unchanged");
});

it("an old message is shown above the new one when it changed", async () => {
  await show({
    action: Action.UPDATED, changed: [Field.MESSAGE], message: "New text.",
    previous: { name: "Hourly build check", timing: base.timing, target: { kind: Kind.NEW }, message: "Old text." },
  });
  await open();
  expect([...el.querySelectorAll(".schedule-card-message")].map((p) => [p.textContent, p.hasAttribute("data-was")]))
    .toEqual([["Old text.", true], ["New text.", false]]);
});

it("a paused or deleted schedule has no next run", async () => {
  await show({ action: Action.PAUSED, state: State.PAUSED });
  expect(label()).toBe("Schedule paused");
  expect(el.querySelector(".schedule-card-next")).toBeNull();
  await show({ action: Action.DELETED, nextAt: timestampFromMs(noon + hour) });
  expect(el.querySelector(".schedule-card")?.getAttribute("data-action")).toBe("deleted");
  expect(el.querySelector(".schedule-card-next")).toBeNull();
});

it("a zone this browser does not know is said in UTC rather than breaking the transcript", async () => {
  await show({ action: Action.CREATED, timing: { case: "cron", value: { expression: "0 9 * * *", timezone: "Mars/Olympus_Mons" } }, nextAt: timestampFromMs(noon) });
  expect(el.querySelector(".schedule-card-next")?.textContent).toBe("next Tue 19 Jan, 12:00 UTC");
});

it("names an action this build does not know plainly, and shows a script's cards under it", async () => {
  await show({ action: 99 as Action });
  expect(label()).toBe("Schedule");
  const source = "await schedule.create({...})";
  await render([
    create(EntrySchema, { kind: { case: "toolCall", value: { id: "s", name: "script", args: JSON.stringify({ source }) } } }),
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "s", output: "{}", presentationJson: JSON.stringify({
      kind: "code_execution", language: "typescript", source, calls: [],
    }), effects: [packEffect(scheduleOf({ action: Action.CREATED }))] } } }),
  ]);
  expect(el.querySelectorAll(".tool-schedules .schedule-card")).toHaveLength(1);
});

it("a result repeated with only images keeps its schedules and count; one with other effects replaces both", async () => {
  const counted = JSON.stringify({ kind: "code_execution", language: "typescript", source: "", logs: [], calls: [], schedules_omitted: 3 });
  const result = (effects: ReturnType<typeof packEffect>[], images: { mediaType: string; data: string }[] = [], presentationJson?: string) =>
    create(EntrySchema, { kind: { case: "toolResult", value: { id: "s", output: "{}", effects, images, presentationJson } } });
  const call = create(EntrySchema, { kind: { case: "toolCall", value: { id: "s", name: "script", args: "{}" } } });
  const first = result([packEffect(scheduleOf({ action: Action.CREATED }))], [], counted);
  const image = result([], [{ mediaType: "image/png", data: "aGVsbG8=" }]);
  const [kept] = blocksOf([call, first, image], 0).blocks;
  expect(kept.schedules?.map((s) => s.name)).toEqual(["Hourly build check"]);
  expect(kept.schedulesOmitted).toBe(3);
  expect(kept.images).toHaveLength(1);
  const commit = result([packEffect(create(CommitSchema, { hash: "abc", subject: "x", author: "a" }))]);
  const [replaced] = blocksOf([call, first, commit], 0).blocks;
  expect(replaced.schedules).toBeUndefined();
  expect(replaced.schedulesOmitted).toBeUndefined();
  await act(async () => root.render(<TranscriptBlock block={replaced} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />));
  expect(el.querySelector(".schedule-card-more")).toBeNull();
  expect(replaced.commits?.map((c) => c.hash)).toEqual(["abc"]);
});

it("reads a count of changes or loads not shown only when it is a whole, safe, non-negative number", async () => {
  const { parsePresentation } = await import("@/lib/chat");
  const valid = { kind: "code_execution", language: "typescript", source: "", logs: [], calls: [] };
  for (const field of ["schedules_omitted", "skills_omitted"] as const) {
    for (const count of [0, 4]) expect(parsePresentation(JSON.stringify({ ...valid, [field]: count }))?.[field]).toBe(count);
    for (const count of [-1, 1.5, 2 ** 60, "1"]) expect(parsePresentation(JSON.stringify({ ...valid, [field]: count })), `${field} ${count}`).toBeUndefined();
  }
});
