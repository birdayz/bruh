// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import ChartView, { themedChart } from "./chart-view";
import { parseChart } from "@/lib/chart";
import type { ChartConfiguration } from "chart.js";

const fake = vi.hoisted(() => ({
  created: vi.fn<(config: ChartConfiguration) => void>(),
  destroyed: vi.fn(),
  active: new Map<HTMLCanvasElement, { destroy: () => void }>(),
  failure: false,
}));
vi.mock("chartjs-adapter-date-fns", () => ({}));
vi.mock("chart.js", () => ({
  registerables: [],
  Chart: class {
    static register() {}
    static getChart(canvas: HTMLCanvasElement) { return fake.active.get(canvas); }
    constructor(private context: CanvasRenderingContext2D, config: ChartConfiguration) {
      fake.active.set(context.canvas, this);
      fake.created(config);
      if (fake.failure) throw new Error("Unsupported scale");
    }
    destroy() {
      fake.active.delete(this.context.canvas);
      fake.destroyed();
    }
    toBase64Image() { return "data:image/png;base64,cG5n"; }
  },
}));

let root: Root;
let container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  fake.created.mockClear();
  fake.destroyed.mockClear();
  fake.failure = false;
  vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockImplementation(function (this: HTMLCanvasElement) {
    return { canvas: this } as CanvasRenderingContext2D;
  });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  expect(fake.active.size).toBe(0);
  container.remove();
  document.documentElement.removeAttribute("style");
  document.documentElement.classList.remove("dark");
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});
const config = () => parseChart(JSON.stringify({
  type: "line",
  data: { labels: ["Mon", "Tue"], datasets: [{ label: "Requests", data: [12, 19] }] },
  options: { plugins: { title: { display: true, text: "Requests by day" } } },
}));
const button = (label: string) => [...container.querySelectorAll("button")].find(element => element.textContent === label)!;

it("renders the canvas, switches to an accessible data table, and downloads a PNG", async () => {
  const original = config();
  const snapshot = JSON.stringify(original);
  const click = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(function (this: HTMLAnchorElement) {
    expect(this.download).toBe("Requests_by_day.png");
    expect(this.href).toBe("data:image/png;base64,cG5n");
  });
  await act(async () => root.render(<ChartView config={original} />));
  expect(container.querySelector('canvas[role="img"]')?.getAttribute("aria-label")).toBe("Requests by day");
  expect(fake.created).toHaveBeenCalledOnce();
  expect(button("Download PNG").disabled).toBe(false);
  await act(async () => button("Data").click());
  expect(button("Data").getAttribute("aria-pressed")).toBe("true");
  expect([...container.querySelectorAll("tbody tr")].map(row => row.textContent)).toEqual(["RequestsMon12", "RequestsTue19"]);
  expect(container.querySelector('th[scope="col"]')).not.toBeNull();
  expect(container.querySelector('[role="region"]')?.getAttribute("tabindex")).toBe("0");
  await act(async () => button("Chart").click());
  expect(fake.created).toHaveBeenCalledOnce();
  await act(async () => button("Download PNG").click());
  expect(click).toHaveBeenCalledOnce();
  expect(JSON.stringify(original)).toBe(snapshot);
});

it("updates mounted charts on theme changes and disconnects its observer on unmount", async () => {
  document.documentElement.style.cssText = "--foreground: #123456; --border: #abcdef; --card: #ffffff";
  await act(async () => root.render(<ChartView config={config()} />));
  expect(fake.created.mock.calls[0][0].options?.color).toBe("#123456");
  await act(async () => {
    document.documentElement.style.cssText = "--foreground: #eeeeee; --border: #444444; --card: #111111";
    document.documentElement.classList.add("dark");
  });
  expect(fake.created).toHaveBeenCalledTimes(2);
  const dark = fake.created.mock.calls[1][0].options;
  expect(dark?.scales?.x?.ticks?.color).toBe("#eeeeee");
  expect(dark?.plugins?.legend?.labels?.color).toBe("#eeeeee");
  expect(fake.destroyed).toHaveBeenCalledOnce();
  await act(async () => root.render(<p>Gone</p>));
  expect(fake.destroyed).toHaveBeenCalledTimes(2);
  await act(async () => document.documentElement.classList.remove("dark"));
  expect(fake.created).toHaveBeenCalledTimes(2);
});

it("cleans up partial charts after a constructor failure without losing data", async () => {
  fake.failure = true;
  await act(async () => root.render(<ChartView config={config()} />));
  expect(container.querySelector('[role="alert"]')?.textContent).toContain("Unsupported scale");
  expect(fake.active.size).toBe(0);
  expect(fake.destroyed).toHaveBeenCalledOnce();
  expect(button("Download PNG").disabled).toBe(true);
  await act(async () => button("Data").click());
  expect(container.querySelectorAll("tbody tr")).toHaveLength(2);
});

it("reports unavailable canvas support locally", async () => {
  vi.mocked(HTMLCanvasElement.prototype.getContext).mockReturnValue(null);
  await act(async () => root.render(<ChartView config={config()} />));
  expect(container.querySelector('[role="alert"]')?.textContent).toContain("Canvas is unavailable.");
  expect(fake.created).not.toHaveBeenCalled();
});

it("paginates large datasets without hiding any rows", async () => {
  const original = config();
  original.data.labels = Array.from({ length: 101 }, (_, i) => `Day ${i + 1}`);
  original.data.datasets[0].data = Array.from({ length: 101 }, (_, i) => i);
  await act(async () => root.render(<ChartView config={original} />));
  await act(async () => button("Data").click());
  expect(container.querySelectorAll("tbody tr")).toHaveLength(100);
  expect(button("Previous rows").disabled).toBe(true);
  await act(async () => button("Next rows").click());
  expect(container.querySelectorAll("tbody tr")).toHaveLength(1);
  expect(container.querySelector("tbody tr")?.textContent).toBe("RequestsDay 101100");
  expect(button("Next rows").disabled).toBe(true);
  await act(async () => button("Previous rows").click());
  expect(container.querySelectorAll("tbody tr")).toHaveLength(100);
});

it("themes custom axes without adding duplicate default axes", () => {
  const original = parseChart('{"type":"line","data":{"datasets":[{"xAxisID":"time","yAxisID":"temperature","data":[1,2]}]},"options":{"scales":{"time":{"type":"time"},"temperature":{"position":"right"}}}}');
  const themed = themedChart(original, { foreground: "white", border: "gray", background: "black", font: "sans-serif" });
  expect(Object.keys(themed.options?.scales ?? {})).toEqual(["time", "temperature"]);
  expect(themed.options?.scales?.temperature?.ticks?.color).toBe("white");
});

it("themes custom radial axes without adding a duplicate default scale", () => {
  const original = parseChart('{"type":"radar","data":{"datasets":[{"rAxisID":"r2","data":[1,2]}]},"options":{"scales":{"r2":{"axis":"r"}}}}');
  const themed = themedChart(original, { foreground: "white", border: "gray", background: "black", font: "sans-serif" });
  expect(Object.keys(themed.options?.scales ?? {})).toEqual(["r2"]);
  expect(themed.options?.scales?.r2?.ticks?.color).toBe("white");
  expect(themed.options?.scales?.r2).toMatchObject({ angleLines: { color: "gray" }, pointLabels: { color: "white" } });
});

it("preserves explicit colors and handles radial charts without cartesian axes", () => {
  const original = parseChart('{"type":"radar","data":{"datasets":[{"data":[1,2]}]},"options":{"color":"red","scales":{"r":{"ticks":{"color":"blue"}}},"plugins":{"legend":{"labels":{"color":"green"}},"tooltip":false}}}');
  const themed = themedChart(original, { foreground: "white", border: "gray", background: "black", font: "sans-serif" });
  expect(themed.options?.color).toBe("red");
  expect(themed.options?.scales?.r?.ticks?.color).toBe("blue");
  expect(themed.options?.scales?.x).toBeUndefined();
  expect(themed.options?.plugins?.legend?.labels?.color).toBe("green");
  expect(themed.options?.plugins?.tooltip).toBe(false);
  // A global borderColor would disable Chart.js's automatic dataset palette.
  expect(themed.options?.borderColor).toBeUndefined();
  expect(themed.options?.responsive).toBe(true);
  expect(themed.options?.animation).toBe(false);
  expect(original.options?.scales?.r?.grid).toBeUndefined();
});
