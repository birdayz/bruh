import { useEffect, useMemo, useRef, useState } from "react";
import { Chart, registerables, type ChartConfiguration } from "chart.js";
import "chartjs-adapter-date-fns";
import { chartTable, chartTitle, type ChartSpec } from "@/lib/chart";

Chart.register(...registerables);

type Fields = Record<string, unknown>;
type ChartTheme = { foreground: string; border: string; background: string; font: string };
function section(parent: Fields, key: string): Fields {
  const value = parent[key] ??= {};
  if (typeof value !== "object" || value === null || Array.isArray(value))
    throw new Error(`Chart option “${key}” must be an object.`);
  return value as Fields;
}

/** Chart.js mutates configuration. Never give it the source used by the table. */
export function themedChart(config: ChartSpec, theme: ChartTheme): ChartConfiguration {
  const result = structuredClone(config) as unknown as Fields;
  const options = section(result, "options");
  options.responsive = true;
  options.maintainAspectRatio = false;
  options.animation = false;
  options.devicePixelRatio = Math.min(window.devicePixelRatio || 1, 2);
  options.color ??= theme.foreground;
  section(options, "font").family ??= theme.font;
  if (options.plugins !== false) {
    const plugins = section(options, "plugins");
    if (plugins.title !== false) {
      // The figure caption owns the title, rather than repeating it in the canvas.
      section(plugins, "title").display = false;
    }
    if (plugins.legend !== false)
      section(section(plugins, "legend"), "labels").color ??= theme.foreground;
    if (plugins.tooltip !== false) {
      const tooltip = section(plugins, "tooltip");
      tooltip.backgroundColor ??= theme.background;
      tooltip.titleColor ??= theme.foreground;
      tooltip.bodyColor ??= theme.foreground;
      tooltip.borderColor ??= theme.border;
      tooltip.borderWidth ??= 1;
    }
  }
  if (config.type !== "pie" && config.type !== "doughnut") {
    const scales = section(options, "scales");
    const axisOf = (id: string) => {
      const scale = section(scales, id);
      return ["x", "y", "r"].includes(id) ? id : scale.axis
        || (["top", "bottom"].includes(String(scale.position)) ? "x"
          : ["left", "right"].includes(String(scale.position)) ? "y" : undefined)
        || (["x", "y", "r"].includes(id[0]?.toLowerCase()) ? id[0].toLowerCase() : undefined)
        || ["x", "y", "r"].find(axis => config.data.datasets.some(dataset => dataset[`${axis}AxisID`] === id));
    };
    for (const axis of config.type === "radar" || config.type === "polarArea" ? ["r"] : ["x", "y"]) {
      if (!Object.keys(scales).some(id => axisOf(id) === axis)) scales[axis] = {};
    }
    for (const key of Object.keys(scales)) {
      const scale = section(scales, key);
      section(scale, "ticks").color ??= theme.foreground;
      section(scale, "grid").color ??= theme.border;
      section(scale, "border").color ??= theme.border;
      section(scale, "title").color ??= theme.foreground;
      if (axisOf(key) === "r") {
        section(scale, "angleLines").color ??= theme.border;
        section(scale, "pointLabels").color ??= theme.foreground;
        section(scale, "ticks").backdropColor ??= theme.background;
      }
    }
  }
  return result as unknown as ChartConfiguration;
}

const PAGE_SIZE = 100;

export default function ChartView({ config }: { config: ChartSpec }) {
  const canvas = useRef<HTMLCanvasElement>(null);
  const chart = useRef<Chart | null>(null);
  const [view, setView] = useState<"chart" | "data">("chart");
  const [error, setError] = useState<string | null>(null);
  const [downloadError, setDownloadError] = useState(false);
  const [ready, setReady] = useState(false);
  const [page, setPage] = useState(0);
  const table = useMemo(() => chartTable(config), [config]);
  const title = chartTitle(config);

  useEffect(() => {
    const element = canvas.current!;
    const destroy = () => {
      // A constructor failure can still have registered a partial chart.
      Chart.getChart(element)?.destroy();
      chart.current = null;
    };
    const draw = () => {
      destroy();
      try {
        const context = element.getContext("2d");
        if (!context) throw new Error("Canvas is unavailable.");
        const style = getComputedStyle(document.documentElement);
        const themed = themedChart(config, {
          foreground: style.getPropertyValue("--foreground").trim() || "#292d29",
          border: style.getPropertyValue("--border").trim() || "#e4e7df",
          background: style.getPropertyValue("--card").trim() || "#ffffff",
          font: getComputedStyle(document.body).fontFamily || "sans-serif",
        });
        chart.current = new Chart(context, themed);
        setError(null);
        setReady(true);
      } catch (failure) {
        destroy();
        setReady(false);
        setError(failure instanceof Error ? failure.message : "Invalid chart options.");
      }
    };
    setPage(0);
    draw();
    const theme = new MutationObserver(draw);
    theme.observe(document.documentElement, { attributes: true, attributeFilter: ["class", "style"] });
    return () => {
      theme.disconnect();
      destroy();
    };
  }, [config]);

  const download = () => {
    try {
      if (!chart.current) return;
      const link = document.createElement("a");
      link.download = `${title.replace(/[^a-z0-9_-]+/gi, "_").slice(0, 80) || "chart"}.png`;
      link.href = chart.current.toBase64Image();
      link.click();
      setDownloadError(false);
    } catch {
      setDownloadError(true);
    }
  };

  return (
    <>
      <div className="chart-controls">
        <div role="group" aria-label="Chart view">
          <button type="button" aria-pressed={view === "chart"} onClick={() => setView("chart")}>Chart</button>
          <button type="button" aria-pressed={view === "data"} onClick={() => setView("data")}>Data</button>
        </div>
        <button type="button" onClick={download} disabled={!ready}>Download PNG</button>
      </div>
      {downloadError && <div className="chart-error" role="alert">Chart download failed.</div>}
      <div hidden={view !== "chart"}>
        {error && <div className="chart-status chart-error" role="alert">Chart could not be rendered. {error}</div>}
        <div className="chart-canvas" hidden={!!error}>
          <canvas ref={canvas} role="img" aria-label={title}>Chart data is available in the Data view.</canvas>
        </div>
      </div>
      {view === "data" && (
        <div className="chart-data">
          {table.rows.length === 0 ? <p>No data.</p> : (
            <>
              <div className="chart-table-scroll" role="region" aria-label={`${title} data`} tabIndex={0}>
                <table>
                  <thead><tr>{table.headers.map(header => <th key={header} scope="col">{header}</th>)}</tr></thead>
                  <tbody>{table.rows.slice(page * PAGE_SIZE, (page + 1) * PAGE_SIZE).map((row, index) => (
                    <tr key={index}>{row.map((cell, column) => <td key={column}>{cell}</td>)}</tr>
                  ))}</tbody>
                </table>
              </div>
              {table.rows.length > PAGE_SIZE && (
                <div className="chart-pagination">
                  <button type="button" disabled={page === 0} onClick={() => setPage(page - 1)}>Previous rows</button>
                  <span>{page * PAGE_SIZE + 1}–{Math.min((page + 1) * PAGE_SIZE, table.rows.length)} of {table.rows.length.toLocaleString()}</span>
                  <button type="button" disabled={(page + 1) * PAGE_SIZE >= table.rows.length} onClick={() => setPage(page + 1)}>Next rows</button>
                </div>
              )}
            </>
          )}
        </div>
      )}
    </>
  );
}
