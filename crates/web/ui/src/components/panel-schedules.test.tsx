// @vitest-environment jsdom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, expect, it, vi } from "vitest";
import { orderSchedules, SchedulesSection, until, type PanelSchedule } from "./panel-schedules";

afterEach(() => vi.unstubAllGlobals());

const NOW = Date.now();
const schedules: PanelSchedule[] = [
  { id: "a", name: "Paused job", timing: { cron: "0 9 * * 1", timezone: "UTC" }, target: { sessionId: null, conversationId: null }, state: "paused", nextAt: null },
  { id: "b", name: "Hourly status", timing: { cron: "0 * * * *", timezone: "Europe/Berlin" }, target: { sessionId: "s1", conversationId: "here" }, state: "active", nextAt: NOW + 30 * 60_000 },
  { id: "c", name: "Reminder", timing: { at: "2030-01-01T09:00:00+01:00" }, target: { sessionId: "s2", conversationId: "elsewhere" }, state: "active", nextAt: NOW + 5 * 60_000 },
];

it("orders active by next run, then paused, then finished", () => {
  expect(orderSchedules(schedules).map((s) => s.id)).toEqual(["c", "b", "a"]);
  expect(until(NOW + 90 * 60_000, NOW)).toBe("in 1h 30m");
  expect(until(NOW - 1000, NOW)).toBe("due now");
});

it("lists the project's schedules, names this chat and opens another", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const fetch = vi.fn(async (_: string) => Response.json({ nextOffset: null, schedules }));
  vi.stubGlobal("fetch", fetch);
  const container = document.createElement("div");
  document.body.append(container);
  const root = createRoot(container);
  const onOpen = vi.fn();
  try {
    await act(async () =>
      root.render(<SchedulesSection project="/my project" conversationId="here" shown={false} onOpen={onOpen} />),
    );
    expect(fetch).not.toHaveBeenCalled();
    await act(async () =>
      root.render(<SchedulesSection project="/my project" conversationId="here" shown onOpen={onOpen} />),
    );
    const url = new URL(fetch.mock.calls[0][0], "http://localhost");
    expect(url.pathname).toBe("/api/schedules");
    expect(url.searchParams.get("project")).toBe("/my project");
    const rows = [...container.querySelectorAll(".sp-schedule")];
    expect(rows.map((r) => r.querySelector(".sp-schedule-name")!.textContent)).toEqual(["Reminder", "Hourly status", "Paused job"]);
    expect(container.querySelector(".sp-counts")!.textContent).toBe("3 · 2 active · 1 paused");
    expect(rows[1].textContent).toContain("this chat");
    expect(rows[1].textContent).toContain("in 30m");
    expect(rows[2].textContent).toContain("paused");
    expect(rows[2].textContent).toContain("new chat");
    await act(async () => rows[0].querySelector<HTMLButtonElement>(".sp-schedule-open")!.click());
    expect(onOpen).toHaveBeenCalledWith("elsewhere");
  } finally {
    act(() => root.unmount());
    container.remove();
  }
});

it("shows nothing when the project has no schedules", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("fetch", vi.fn(async () => Response.json({ nextOffset: null, schedules: [] })));
  const container = document.createElement("div");
  const root = createRoot(container);
  await act(async () => root.render(<SchedulesSection project="/p" conversationId="x" shown onOpen={() => {}} />));
  expect(container.innerHTML).toBe("");
  act(() => root.unmount());
});
