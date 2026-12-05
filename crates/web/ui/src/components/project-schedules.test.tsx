// @vitest-environment jsdom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it, vi } from "vitest";
import { ProjectSchedules } from "./project-schedules";

it("shows project and global runs with schedule and error filters", async () => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  const fetch = vi.fn(async (path: string) => {
    const url = new URL(path, "http://localhost");
    const project = url.searchParams.get("project");
    const single = url.searchParams.has("id");
    const errorsOnly = url.searchParams.get("errorsOnly") === "true";
    if (url.pathname === "/api/schedules") {
      return Response.json({ nextOffset: null, schedules: [{
        id: "hourly", name: "Hourly status", timing: { cron: "0 * * * *", timezone: "Europe/Berlin" },
        target: { sessionId: null }, nextAt: 1_800_000_000_000, state: "active",
      }] });
    }
    const times = { startedAt: 1_800_000_000_000, scheduledAt: 1_800_000_000_000, finishedAt: 1_800_000_000_100 };
    return Response.json({ nextOffset: null, runs: [
      { ...times, id: "a", name: "Hourly status", status: "failed", error: "The conversation turn failed", conversationId: "result" },
      ...(!single && !errorsOnly ? [{ ...times, id: "b", name: "Reminder", status: "completed", conversationId: null }] : []),
      ...(!project ? [{ ...times, id: "c", name: "Another job", status: "completed", project: "/other", conversationId: null }] : []),
    ] });
  });
  vi.stubGlobal("fetch", fetch);
  const container = document.createElement("div");
  document.body.append(container);
  const root = createRoot(container);
  const onOpen = vi.fn();
  async function expand() {
    await act(async () => {
      const details = container.querySelector("details")!;
      details.open = true;
      details.dispatchEvent(new Event("toggle"));
    });
  }
  try {
    await act(async () => root.render(<ProjectSchedules project="/my project" onOpen={onOpen} />));
    expect(fetch).not.toHaveBeenCalled();
    await expand();
    expect(container.textContent).toContain("Europe/Berlin");
    expect(container.textContent).toContain("Reminder");
    expect(container.textContent).toContain("The conversation turn failed");
    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='Runs for Hourly status']")!.click());
    expect(container.textContent).not.toContain("Reminder");
    expect(fetch.mock.calls.some(([url]) => url.includes("id=hourly"))).toBe(true);
    const button = (text: string) => [...container.querySelectorAll("button")].find((button) => button.textContent === text)!;
    await act(async () => button("Open conversation").click());
    expect(onOpen).toHaveBeenCalledWith("result");
    await act(async () => button("All schedules").click());
    await act(async () => container.querySelector<HTMLInputElement>("input[type=checkbox]")!.click());
    expect(container.textContent).not.toContain("Reminder");
    expect(fetch.mock.calls.some(([url]) => url.includes("errorsOnly=true"))).toBe(true);
    await act(async () => root.render(<ProjectSchedules key="global" onOpen={onOpen} />));
    await expand();
    expect(container.textContent).toContain("/other");
  } finally {
    await act(async () => root.unmount());
    container.remove();
    vi.unstubAllGlobals();
  }
});
