// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { TranscriptBlock } from "./transcript";
import type { ChartSpec } from "@/lib/chart";

vi.mock("./chart-view", () => ({
  default: ({ config }: { config: ChartSpec }) => <div data-chart-type={config.type}>Plotted chart</div>,
}));

let root: Root;
let container: HTMLDivElement;
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

const source = '{"type":"line","data":{"labels":["Mon","Tue"],"datasets":[{"label":"Requests","data":[12,19]}]}}';
const fence = `\`\`\`chart\n${source}\n\`\`\``;
async function render(text: string, streaming = false) {
  await act(async () => root.render(
    <TranscriptBlock block={{ key: 1, kind: "assistant", text, streaming }} onPreview={() => {}} showIdentity={false} speaker={null} colorOf={() => ""} />,
  ));
  // Settle the renderer's lazy import as well as Streamdown's block parsing.
  await act(async () => new Promise(resolve => setTimeout(resolve, 0)));
}

it("renders charts through real transcript Markdown and retains prose and source", async () => {
  await render(`Before chart.\n\n${fence}\n\nAfter chart.`);
  expect(container.querySelectorAll("figure.chart-block")).toHaveLength(1);
  expect(container.querySelector("[data-chart-type]")?.getAttribute("data-chart-type")).toBe("line");
  expect(container.textContent).toContain("Before chart.");
  expect(container.textContent).toContain("After chart.");
  expect(container.querySelector(".chart-source pre")?.textContent?.trim()).toBe(source);
  expect(container.querySelector('[aria-label="Copy message"]')).not.toBeNull();
});

it("waits for a streaming fence to close without showing a JSON error", async () => {
  await render('```chart\n{"type":', true);
  expect(container.querySelector('[role="status"]')?.textContent).toBe("Drawing chart…");
  expect(container.querySelector('[role="alert"]')).toBeNull();
  expect(container.querySelector("[data-chart-type]")).toBeNull();
  // Even valid JSON is not plotted while its fence is still open.
  await render(`\`\`\`chart\n${source}`, true);
  expect(container.querySelector('[role="status"]')?.textContent).toBe("Drawing chart…");
  await render(fence, true);
  expect(container.querySelector("[data-chart-type]")).not.toBeNull();
  expect(container.querySelector('[role="alert"]')).toBeNull();
  // Restored/finished history has exactly the same representation.
  await render(fence);
  expect(container.querySelectorAll("[data-chart-type]")).toHaveLength(1);
});

it("keeps invalid charts local and the original source readable", async () => {
  await render('Before.\n\n```chart\nnot json <img src="https://example.com/leak">\n```\n\nAfter.');
  expect(container.querySelector('[role="alert"]')?.textContent).toContain("valid JSON");
  expect(container.querySelector(".chart-source pre")?.textContent).toContain('<img src="https://example.com/leak">');
  expect(container.querySelector("img")).toBeNull();
  expect(container.textContent).toContain("After.");
});

it("does not interpret ordinary code or a chart example inside a longer fence", async () => {
  await render(`Inline \`chart\`.\n\n\`\`\`json\n${source}\n\`\`\`\n\n\`\`\`\`markdown\n${fence}\n\`\`\`\``);
  expect(container.querySelector(".chart-block")).toBeNull();
  expect(container.textContent).toContain("```chart");
  expect(container.querySelector('[data-language="json"]')).not.toBeNull();
});

it("uses the Markdown parser for tilde fences, CRLF, and charts inside lists", async () => {
  await render(`- A chart\r\n\r\n  ~~~chart\r\n  ${source}\r\n  ~~~\r\n\r\nFollowing paragraph.`);
  expect(container.querySelector("li .chart-block [data-chart-type]")).not.toBeNull();
  expect(container.textContent).toContain("Following paragraph.");
});

it("shows a completed malformed chart as an error rather than pending forever", async () => {
  await render('```chart\n{"type":');
  expect(container.querySelector('[role="alert"]')?.textContent).toContain("valid JSON");
  expect(container.querySelector('[role="status"]')).toBeNull();
});
