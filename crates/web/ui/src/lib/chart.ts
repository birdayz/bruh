import type { ChartConfiguration } from "chart.js";

export const chartTypes = ["line", "bar", "pie", "doughnut", "scatter", "bubble", "radar", "polarArea"] as const;
type ChartType = typeof chartTypes[number];
type ChartPoint = number | null | [number, number] | { x: string | number; y: number | null; r?: number };
export type ChartSpec = {
  type: ChartType;
  data: {
    labels?: (string | number | string[])[];
    datasets: {
      label?: string;
      type?: ChartType;
      data: ChartPoint[];
      [key: string]: unknown;
    }[];
  };
  options?: ChartConfiguration["options"];
};

const MAX_SOURCE_BYTES = 256 * 1024;
const MAX_POINTS = 10_000;
const workCounts = new Set(["count", "maxTicksLimit", "sampleSize", "samples"]);
const timeUnits = ["millisecond", "second", "minute", "hour", "day", "week", "month", "quarter", "year"];
const forbiddenKeys = new Set(["__proto__", "prototype", "constructor", "callbacks", "external", "onClick", "onHover", "onResize", "onProgress", "onComplete"]);
const object = (value: unknown): value is Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value);
const chartType = (value: unknown): value is ChartType =>
  typeof value === "string" && chartTypes.includes(value as ChartType);

function checkNumber(value: number): void {
  if (!Number.isFinite(value)) throw new Error("Chart values must be finite numbers.");
  if (value !== 0 && (Math.abs(value) < 1e-100 || Math.abs(value) > 1e100))
    throw new Error("Nonzero chart numbers must have a magnitude between 1e-100 and 1e100.");
}

function checkJson(value: unknown, depth = 0): void {
  if (depth > 20) throw new Error("Charts support at most 20 levels of JSON nesting.");
  if (typeof value === "number") checkNumber(value);
  if (typeof value === "string") {
    // Chart.js coerces some text coordinates/options, including percentages.
    for (const number of [Number(value), value.trim().endsWith("%") ? Number.parseFloat(value) : NaN])
      if (!Number.isNaN(number)) checkNumber(number);
  }
  if (value !== null && typeof value === "object") {
    for (const [key, child] of Object.entries(value)) {
      if (forbiddenKeys.has(key) || key.startsWith("_")) throw new Error(`Chart field “${key}” is not supported.`);
      if (workCounts.has(key) && (typeof child !== "number" || !Number.isInteger(child) || child < 1 || child > 1_000))
        throw new Error(`Chart field “${key}” must be a whole number from 1 to 1,000.`);
      if (key === "parsing" && child !== true)
        throw new Error("Custom chart parsing is not supported.");
      if (key === "indexAxis" && (typeof child !== "string" || !["x", "y", "r"].includes(child)))
        throw new Error("Chart indexAxis must be x, y or r.");
      if (key === "stepSize" && (typeof child !== "number" || !(child > 0)))
        throw new Error("Chart tick stepSize must be a positive number.");
      if (key === "major" && object(child) && child.enabled !== undefined && child.enabled !== false)
        throw new Error("Automatic major ticks are not supported.");
      if (key === "precision" && (typeof child !== "number" || !Number.isInteger(child) || child < 0 || child > 20))
        throw new Error("Chart tick precision must be a whole number from 0 to 20.");
      if ((key === "circumference" || key === "angle") && (typeof child !== "number" || child < 0 || child > 360))
        throw new Error(`Chart ${key} must be between 0 and 360 degrees.`);
      checkJson(child, depth + 1);
    }
  }
}

function point(value: unknown): boolean {
  return value === null || typeof value === "number"
    || (Array.isArray(value) && value.length === 2 && value.every(v => typeof v === "number"))
    || (object(value) && (typeof value.x === "string" || typeof value.x === "number")
      && (value.y === null || typeof value.y === "number")
      && (value.r === undefined || (typeof value.r === "number" && value.r >= 0)));
}

/** JSON data only. Never evaluate model output or revive callback/plugin functions. */
export function parseChart(source: string): ChartSpec {
  if (source.length > MAX_SOURCE_BYTES || new TextEncoder().encode(source).length > MAX_SOURCE_BYTES)
    throw new Error("Chart source exceeds 256 KiB.");
  let config: unknown;
  try {
    config = JSON.parse(source);
  } catch {
    throw new Error("Chart source must be valid JSON.");
  }
  checkJson(config);
  if (!object(config) || !chartType(config.type))
    throw new Error(`Chart type must be one of: ${chartTypes.join(", ")}.`);
  if ("plugins" in config) throw new Error("Custom chart plugins are not supported.");
  if (config.options !== undefined && !object(config.options))
    throw new Error("Chart options must be an object.");
  if (!object(config.data) || !Array.isArray(config.data.datasets) || config.data.datasets.length === 0)
    throw new Error("Chart data must contain at least one dataset.");
  if (config.data.datasets.length > 20) throw new Error("Charts support at most 20 datasets.");
  const labels = config.data.labels;
  if (labels !== undefined && (!Array.isArray(labels) || labels.length > MAX_POINTS
    || !labels.every(label => typeof label === "string" || typeof label === "number"
      || (Array.isArray(label) && label.every(line => typeof line === "string")))))
    throw new Error("Chart labels must be an array of up to 10,000 text or numeric labels.");
  let points = 0;
  for (const dataset of config.data.datasets) {
    if (!object(dataset) || !Array.isArray(dataset.data))
      throw new Error("Each chart dataset must contain a data array.");
    if (dataset.label !== undefined && typeof dataset.label !== "string")
      throw new Error("Dataset labels must be text.");
    if (dataset.type !== undefined && !chartType(dataset.type))
      throw new Error("Unsupported dataset chart type.");
    points += dataset.data.length;
    if (points > MAX_POINTS) throw new Error("Charts support at most 10,000 total data points.");
    if (!dataset.data.every(point))
      throw new Error("Chart data must contain numbers, nulls, ranges, or {x, y} points with an optional radius r.");
  }
  // Only these configuration fields cross into the chart library.
  const result = { type: config.type, data: config.data, options: config.options } as ChartSpec;
  checkScales(result);
  return result;
}

/** Chart.js has loops controlled by options, independently of the input size. */
function checkScales(config: ChartSpec): void {
  const options = config.options;
  const scales: unknown = options?.scales;
  if (scales === undefined) return;
  if (!object(scales) || Object.keys(scales).length > 10)
    throw new Error("Charts support at most 10 axis scales.");
  for (const [id, scale] of Object.entries(scales)) {
    if (!object(scale)) throw new Error("Chart axis scales must be objects.");
    if (scale.axis !== undefined && (typeof scale.axis !== "string" || !["x", "y", "r"].includes(scale.axis)))
      throw new Error("Chart scale axis must be x, y or r.");
    if (scale.position !== undefined && !object(scale.position)
      && (typeof scale.position !== "string" || !["top", "bottom", "left", "right", "center", "chartArea"].includes(scale.position)))
      throw new Error("Unsupported chart scale position.");
    if (scale.type !== undefined && (typeof scale.type !== "string"
      || !["category", "linear", "logarithmic", "time", "timeseries", "radialLinear"].includes(scale.type)))
      throw new Error("Unsupported chart scale type.");
    const time = scale.time;
    if (object(time)) {
      for (const key of ["unit", "minUnit", "round"]) {
        const unit = time[key];
        if (unit !== undefined && !(key !== "minUnit" && unit === false)
          && (typeof unit !== "string" || !timeUnits.includes(unit))) throw new Error("Unsupported chart time unit.");
      }
    }
    if (scale.type === "time" || scale.type === "timeseries") {
      const step = object(scale.ticks) ? scale.ticks.stepSize : undefined;
      if (step !== undefined && !Number.isSafeInteger(step))
        throw new Error("Time axis tick stepSize must be a positive whole number.");
    }
    const axis = ["x", "y", "r"].includes(id) ? id : scale.axis
      || (["top", "bottom"].includes(String(scale.position)) ? "x"
        : ["left", "right"].includes(String(scale.position)) ? "y" : undefined)
      || (["x", "y", "r"].includes(id[0]?.toLowerCase()) ? id[0].toLowerCase() : undefined)
      || ["x", "y"].find(a => config.data.datasets.some(dataset => dataset[`${a}AxisID`] === id));
    const indexAxis = (type: string) => {
      const defaults: unknown = options?.datasets;
      const dataset = object(defaults) ? defaults[type] : undefined;
      return (object(dataset) && dataset.indexAxis) || options?.indexAxis || "x";
    };
    const categoryAxes: unknown[] = [
      ...(["line", "bar"].includes(config.type) ? [indexAxis(config.type)] : []),
      ...config.data.datasets.filter(dataset => ["line", "bar"].includes(dataset.type ?? config.type))
        .map(dataset => dataset.indexAxis || indexAxis(dataset.type ?? config.type)),
    ];
    const defaultCategory = scale.type === undefined && categoryAxes.includes(axis);
    if (scale.type === "category" || defaultCategory) {
      for (const key of ["min", "max"]) {
        const limit = scale[key];
        if (limit !== undefined && typeof limit !== "string"
          && (typeof limit !== "number" || !Number.isInteger(limit) || limit < 0 || limit >= MAX_POINTS))
          throw new Error("Numeric category axis limits must be label indices from 0 to 9,999.");
      }
    }
  }
}

export function chartTitle(config: ChartSpec): string {
  const title = config.options?.plugins?.title?.text;
  const text = typeof title === "string" ? title
    : Array.isArray(title) && title.every(line => typeof line === "string") ? title.join(" ") : "";
  return text.trim() ? text : "Chart";
}

export function chartTable(config: ChartSpec): { headers: string[]; rows: string[][] } {
  const rows: string[][] = [];
  const radius = config.data.datasets.some(dataset =>
    dataset.data.some(value => object(value) && value.r !== undefined));
  for (const [series, dataset] of config.data.datasets.entries()) {
    for (const [index, value] of dataset.data.entries()) {
      const label = config.data.labels?.[index] ?? index + 1;
      const xy = object(value);
      const tuple = Array.isArray(value) && ["line", "scatter", "bubble"].includes(dataset.type ?? config.type);
      const row = [
        dataset.label ?? `Series ${series + 1}`,
        String(xy ? value.x : tuple ? value[0] : Array.isArray(label) ? label.join(" / ") : label),
        xy ? String(value.y ?? "—") : tuple ? String(value[1]) : Array.isArray(value) ? value.join(" – ") : String(value ?? "—"),
      ];
      if (radius) row.push(xy ? String(value.r ?? "—") : "—");
      rows.push(row);
    }
  }
  return { headers: ["Series", "Label / X", "Value / Y", ...(radius ? ["Size"] : [])], rows };
}
