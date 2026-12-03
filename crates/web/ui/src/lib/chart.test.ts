import { describe, expect, it } from "vitest";
import { chartTable, chartTitle, chartTypes, parseChart } from "./chart";

const source = (fields: Record<string, unknown> = {}) => JSON.stringify({
  type: "line",
  data: { datasets: [{ data: [1, 2] }] },
  ...fields,
});
const parse = (fields: Record<string, unknown> = {}) => parseChart(source(fields));

const supportedTypes = ["line", "bar", "pie", "doughnut", "scatter", "bubble", "radar", "polarArea"];

describe("parseChart", () => {
  it("advertises exactly the supported built-in chart types", () => {
    expect(chartTypes).toEqual(supportedTypes);
  });

  it.each(supportedTypes)("accepts a %s chart", type => {
    const fields = { type, data: { labels: ["First", "Second"], datasets: [{ label: "Values", data: [0, null] }] } };
    expect(parse(fields)).toEqual(fields);
  });

  it("preserves mixed chart datasets and ordinary Chart.js options", () => {
    const fields = {
      type: "bar",
      data: {
        labels: ["Jan", "Feb"],
        datasets: [
          { type: "bar", label: "Actual", data: [2, 4], backgroundColor: ["red", "blue"], stack: "total" },
          { type: "line", label: "Target", data: [3, 3], borderColor: "green", tension: 0.3, yAxisID: "target" },
        ],
      },
      options: {
        indexAxis: "y",
        responsive: true,
        plugins: { title: { display: true, text: "Targets" }, legend: { display: false } },
        scales: { x: { stacked: true }, target: { min: 0, max: 10, position: "right" } },
      },
    };
    expect(parse(fields)).toEqual(fields);
  });

  it("accepts time scales with ISO timestamp and epoch-millisecond points", () => {
    const fields = {
      data: {
        datasets: [{ label: "Temperature", data: [
          { x: "2026-05-01T00:00:00Z", y: 0 },
          { x: 1_777_593_600_000, y: null },
        ] }],
      },
      options: { spanGaps: false, scales: { x: { type: "time", time: { unit: "day" } } } },
    };
    expect(parse(fields)).toMatchObject(fields);
  });

  it("preserves numeric, null, floating-range, XY and bubble points without coercion", () => {
    const data = [0, -2.5, null, [-3, 8], [7, 2], { x: 0, y: 0 }, { x: "12:00", y: null }, { x: 4, y: 5, r: 0 }, { x: 8, y: 2, r: 1.5 }];
    expect(parse({ data: { datasets: [{ data }] } }).data.datasets[0].data).toEqual(data);
  });

  it("allows numeric and multiline labels, empty data and absent options", () => {
    const data = { labels: [0, "", ["Room", "North"], []], datasets: [{ label: "", data: [] }] };
    expect(parse({ data })).toEqual({ type: "line", data });
    expect(parse().options).toBeUndefined();
  });

  it("only passes type, data and options through to Chart.js", () => {
    const config = parse({ id: "untrusted", canvas: "not a canvas", extra: { arbitrary: true } });
    expect(Object.keys(config)).toEqual(["type", "data", "options"]);
    expect(config).toEqual({ type: "line", data: { datasets: [{ data: [1, 2] }] } });
  });

  it.each(["", "undefined", "{", "{\"type\":\"line\",}", "{type: 'line'}", "```chart\n{}\n```", "{\"options\": () => 1}"])("rejects non-JSON source %j", text => {
    expect(() => parseChart(text)).toThrow("Chart source must be valid JSON.");
  });

  it.each(["null", "[]", "false", "42", '"line"', "{}"])("rejects a non-chart JSON root %s", text => {
    expect(() => parseChart(text)).toThrow("Chart type must be one of:");
  });

  it.each(["horizontalBar", "Line", "area", "", null, 1, [], {}].map(type => ({ type })))("rejects unsupported chart type $type", ({ type }) => {
    expect(() => parse({ type })).toThrow("Chart type must be one of:");
  });

  it.each([null, false, 1, "options", []].map(options => ({ options })))("rejects non-object options $options", ({ options }) => {
    expect(() => parse({ options })).toThrow("Chart options must be an object.");
  });

  it.each([undefined, null, [], {}, { datasets: null }, { datasets: {} }, { datasets: [] }].map(data => ({ data })))("requires at least one dataset in data $data", ({ data }) => {
    expect(() => parse({ data })).toThrow("Chart data must contain at least one dataset.");
  });

  it.each([null, [], 1, "dataset", {}, { data: null }, { data: 1 }, { data: {} }].map(dataset => ({ dataset })))("rejects a dataset without a data array $dataset", ({ dataset }) => {
    expect(() => parse({ data: { datasets: [dataset] } })).toThrow("Each chart dataset must contain a data array.");
  });

  it.each([null, false, 1, [], {}].map(label => ({ label })))("rejects a non-text dataset label $label", ({ label }) => {
    expect(() => parse({ data: { datasets: [{ label, data: [] }] } })).toThrow("Dataset labels must be text.");
  });

  it.each([null, false, "area", "Line", 1, []].map(type => ({ type })))("rejects unsupported dataset type $type", ({ type }) => {
    expect(() => parse({ data: { datasets: [{ type, data: [] }] } })).toThrow("Unsupported dataset chart type.");
  });

  it.each([null, "A", 1, {}, [null], [false], [{}], [[1]], [["A", null]], [[["A"]]]].map(labels => ({ labels })))("rejects invalid labels $labels", ({ labels }) => {
    expect(() => parse({ data: { labels, datasets: [{ data: [] }] } })).toThrow("Chart labels must be an array");
  });

  it.each<[string, unknown]>([
    ["numeric string", "3"], ["boolean", true], ["empty object", {}],
    ["empty range", []], ["short range", [1]], ["long range", [1, 2, 3]],
    ["text range", ["1", 2]], ["null range endpoint", [1, null]], ["nested range", [[1], [2]]],
    ["missing X", { y: 1 }], ["missing Y", { x: 1 }], ["null X", { x: null, y: 1 }],
    ["object X", { x: {}, y: 1 }], ["text Y", { x: 1, y: "2" }], ["boolean Y", { x: 1, y: false }],
    ["negative radius", { x: 1, y: 2, r: -1 }], ["null radius", { x: 1, y: 2, r: null }],
    ["text radius", { x: 1, y: 2, r: "3" }],
  ])("rejects an invalid %s point", (_name, value) => {
    expect(() => parse({ data: { datasets: [{ data: [value] }] } })).toThrow("Chart data must contain numbers, nulls, ranges, or {x, y} points");
  });
});

describe("chart safety and bounds", () => {
  it.each(["__proto__", "prototype", "constructor", "callbacks", "external", "onClick", "onHover", "onResize", "onProgress", "onComplete"])("rejects unsafe %s keys at every nesting level", key => {
    expect(() => parse({ [key]: { polluted: true } })).toThrow(`Chart field “${key}” is not supported.`);
    expect(() => parse({ options: { plugins: { title: { text: [{ [key]: "blocked" }] } } } })).toThrow(`Chart field “${key}” is not supported.`);
    expect(Object.prototype).not.toHaveProperty("polluted");
  });

  it.each([null, [], [{ id: "untrusted" }]].map(plugins => ({ plugins })))("rejects top-level custom plugins $plugins", ({ plugins }) => {
    expect(() => parse({ plugins })).toThrow("Custom chart plugins are not supported.");
  });

  it("never evaluates code-shaped JSON strings", () => {
    const text = '(() => { throw new Error("must not run"); })()';
    const config = parse({ options: { plugins: { title: { text } } } });
    expect(chartTitle(config)).toBe(text);
  });

  it.each<[string, Record<string, unknown>]>([
    ["numeric data", { data: { datasets: [{ data: ["overflow"] }] } }],
    ["range endpoint", { data: { datasets: [{ data: [[0, "overflow"]] }] } }],
    ["X coordinate", { data: { datasets: [{ data: [{ x: "overflow", y: 1 }] }] } }],
    ["Y coordinate", { data: { datasets: [{ data: [{ x: 1, y: "overflow" }] }] } }],
    ["bubble radius", { data: { datasets: [{ data: [{ x: 1, y: 1, r: "overflow" }] }] } }],
    ["numeric label", { data: { labels: ["overflow"], datasets: [{ data: [1] }] } }],
    ["axis option", { options: { scales: { y: { max: "overflow" } } } }],
    ["unused root field", { metadata: "overflow" }],
  ])("rejects non-finite %s, even when valid JSON overflows", (_name, fields) => {
    for (const number of ["1e400", "-1e400"]) {
      expect(() => parseChart(source(fields).replaceAll('"overflow"', number))).toThrow("Chart values must be finite numbers.");
    }
  });

  it("accepts exactly 20 datasets but rejects 21", () => {
    const datasets = Array.from({ length: 20 }, () => ({ data: [] }));
    expect(parse({ data: { datasets } }).data.datasets).toHaveLength(20);
    expect(() => parse({ data: { datasets: [...datasets, { data: [] }] } })).toThrow("Charts support at most 20 datasets.");
  });

  it("counts the 10,000-point limit across all datasets, including nulls and ranges", () => {
    const datasets = [{ data: Array(5_000).fill(null) }, { data: Array.from({ length: 5_000 }, () => [0, 1]) }];
    expect(parse({ data: { datasets } }).data.datasets[1].data).toHaveLength(5_000);
    expect(() => parse({ data: { datasets: [datasets[0], { data: [...datasets[1].data, 0] }] } })).toThrow("Charts support at most 10,000 total data points.");
  });

  it("bounds labels independently of the number of data points", () => {
    const labels = Array(10_000).fill("A");
    expect(parse({ data: { labels, datasets: [{ data: [] }] } }).data.labels).toHaveLength(10_000);
    expect(() => parse({ data: { labels: [...labels, "B"], datasets: [{ data: [] }] } })).toThrow("Chart labels must be an array of up to 10,000");
  });

  it("accepts 20 levels of JSON nesting but rejects 21, even in ignored fields", () => {
    const nested = (levels: number) => {
      let value: unknown = 0;
      for (let i = 0; i < levels; i++) value = { nested: value };
      return value;
    };
    expect(() => parse({ metadata: nested(19) })).not.toThrow();
    expect(() => parse({ metadata: nested(20) })).toThrow("Charts support at most 20 levels of JSON nesting.");
  });

  it("accepts exactly 256 KiB of ASCII source and rejects the next byte", () => {
    const text = source();
    const atLimit = text + " ".repeat(256 * 1024 - text.length);
    expect(parseChart(atLimit)).toEqual(parseChart(text));
    expect(() => parseChart(atLimit + " ")).toThrow("Chart source exceeds 256 KiB.");
  });

  it("measures the source limit in UTF-8 bytes, not UTF-16 code units", () => {
    const text = source({ options: { plugins: { title: { text: "温度 🌡️" } } } });
    const atLimit = text + " ".repeat(256 * 1024 - new TextEncoder().encode(text).length);
    expect(atLimit.length).toBeLessThan(256 * 1024);
    expect(parseChart(atLimit)).toEqual(parseChart(text));
    expect(() => parseChart(atLimit + " ")).toThrow("Chart source exceeds 256 KiB.");
  });
});

describe("chart work controls", () => {
  const scopes: { name: string; wrap: (settings: Record<string, unknown>) => Record<string, unknown> }[] = [
    { name: "axis ticks", wrap: ticks => ({ options: { scales: { y: { type: "linear", ticks } } } }) },
    { name: "dataset defaults", wrap: settings => ({ options: { datasets: { doughnut: settings } } }) },
    { name: "dataset overrides", wrap: settings => ({ data: { datasets: [{ data: [1], ...settings }] } }) },
    { name: "plugin options", wrap: settings => ({ options: { plugins: { decimation: settings } } }) },
    { name: "nested arrays", wrap: settings => ({ metadata: [{ settings }] }) },
  ];

  it.each(["_fallback", "_scriptable", "_indexable", "_proxy", "_data", "_parsed", "_decimated", "_custom", "_private"])("rejects internal %s keys in all scopes", key => {
    expect(() => parse({ [key]: "blocked" })).toThrow(`Chart field “${key}” is not supported.`);
    for (const { wrap } of scopes)
      expect(() => parse(wrap({ [key]: "blocked" }))).toThrow(`Chart field “${key}” is not supported.`);
  });

  it.each(scopes)("rejects parsing overrides that would make the data view inaccurate in $name", ({ wrap }) => {
    expect(() => parse(wrap({ parsing: true }))).not.toThrow();
    for (const parsing of [false, null, {}, { yAxisKey: "alternate" }, { key: "other" }])
      expect(() => parse(wrap({ parsing }))).toThrow("Custom chart parsing is not supported.");
  });

  it("rejects the exact cyclic resolver fallback configuration", () => {
    expect(() => parse({ options: { font: { _fallback: "b" }, b: { _fallback: "c" }, c: { _fallback: "b" } } })).toThrow("_fallback");
  });

  it.each(["count", "maxTicksLimit", "sampleSize", "samples"])("bounds %s in every override scope", key => {
    for (const { wrap } of scopes) {
      for (const value of [1, 1_000]) expect(() => parse(wrap({ [key]: value }))).not.toThrow();
      for (const value of [0, -1, 0.5, 1_000.5, 1_001, 1e20, "10", null, [], {}])
        expect(() => parse(wrap({ [key]: value }))).toThrow(`Chart field “${key}” must be a whole number from 1 to 1,000.`);
    }
  });

  it.each(scopes)("bounds precision and positive step sizes in $name", ({ wrap }) => {
    for (const precision of [0, 20]) expect(() => parse(wrap({ precision }))).not.toThrow();
    for (const precision of [-1, 0.5, 21, "2", null, []])
      expect(() => parse(wrap({ precision }))).toThrow("Chart tick precision must be a whole number from 0 to 20.");
    for (const stepSize of [0.1, 1, 1_000]) expect(() => parse(wrap({ stepSize }))).not.toThrow();
    for (const stepSize of [0, -1, "1", null, [], {}])
      expect(() => parse(wrap({ stepSize }))).toThrow("Chart tick stepSize must be a positive number.");
  });

  it.each(["angle", "circumference"])("bounds %s in every override scope", key => {
    for (const { wrap } of scopes) {
      for (const value of [0, 0.5, 360]) expect(() => parse(wrap({ [key]: value }))).not.toThrow();
      for (const value of [-1, 360.1, 1e20, "360", null, [], {}])
        expect(() => parse(wrap({ [key]: value }))).toThrow(`Chart ${key} must be between 0 and 360 degrees.`);
    }
  });

  it.each(scopes)("does not enable automatic major tick generation through $name", ({ wrap }) => {
    for (const major of [{}, { enabled: false }]) expect(() => parse(wrap({ major }))).not.toThrow();
    for (const enabled of [true, 1, "true", "false", null, [], {}])
      expect(() => parse(wrap({ major: { enabled } }))).toThrow("Automatic major ticks are not supported.");
  });

  it.each([0, -1e100, -1e-100, 1e-100, 1e100])("accepts a finite magnitude boundary %s", value => {
    expect(parse({ data: { datasets: [{ data: [value] }] } }).data.datasets[0].data).toEqual([value]);
  });

  it.each([5e-324, -5e-324, 1e-101, -1e-101, 1e101, -1e101, Number.MAX_VALUE])("rejects unsafe numeric magnitude %s throughout the config", value => {
    for (const fields of [
      { data: { datasets: [{ data: [value] }] } },
      { data: { datasets: [{ data: [[0, value]] }] } },
      { data: { datasets: [{ data: [{ x: value, y: 0 }] }] } },
      { data: { labels: [value], datasets: [{ data: [1] }] } },
      { options: { scales: { y: { type: "linear", min: value } } } },
      { metadata: [{ value }] },
    ]) expect(() => parse(fields)).toThrow("Nonzero chart numbers must have a magnitude between 1e-100 and 1e100.");
  });

  it.each(["5e-324", "-5e-324", "1e-101", "-1e101", "  1e101  ", "1e101%", "5e-324%", "1e400", "-Infinity", "1e400%"])("rejects unsafe numeric text %j before Chart.js can coerce it", value => {
    for (const fields of [
      { options: { scales: { y: { type: "linear", min: value, max: 1, ticks: { count: 2 } } } } },
      { data: { datasets: [{ data: [{ x: value, y: 1 }] }] } },
      { options: { scales: { y: { grace: value } } } },
      { options: { plugins: { title: { text: value } } } },
    ]) expect(() => parse(fields)).toThrow(/finite numbers|magnitude between/);
  });

  it.each(["0", "-0", "1e-100", "1e100", "20%", "2026-05-01T00:00:00Z", "rgb(10, 20, 30)", "Infinity Pool", "5e-324px"])("preserves safe text %j without coercing it", text => {
    expect(chartTitle(parse({ options: { plugins: { title: { text } } } }))).toBe(text);
  });

  it("rejects the subnormal linear-minimum hang with numeric or string input", () => {
    for (const min of [5e-324, "5e-324"])
      expect(() => parse({ options: { scales: { y: { type: "linear", min, max: 1, ticks: { count: 2 } } } } })).toThrow("magnitude between");
  });
});

describe("chart scale validation", () => {
  it("accepts exactly ten scales but rejects eleven", () => {
    const scales = Object.fromEntries(Array.from({ length: 10 }, (_, i) => [`x${i}`, { type: "linear", axis: "x" }]));
    expect(Object.keys(parse({ options: { scales } }).options?.scales ?? {})).toHaveLength(10);
    expect(() => parse({ options: { scales: { ...scales, x10: { type: "linear", axis: "x" } } } })).toThrow("Charts support at most 10 axis scales.");
  });

  it.each([null, false, [], 1, "scales"].map(scales => ({ scales })))("rejects non-object scales $scales", ({ scales }) => {
    expect(() => parse({ options: { scales } })).toThrow("Charts support at most 10 axis scales.");
  });

  it.each([null, false, [], 1, "scale"].map(scale => ({ scale })))("rejects non-object axis scale $scale", ({ scale }) => {
    expect(() => parse({ options: { scales: { x: scale } } })).toThrow("Chart axis scales must be objects.");
  });

  it.each([null, false, 1, "X", "custom", [], ["x"], ["y"], {}].map(indexAxis => ({ indexAxis })))("rejects invalid or coerced indexAxis $indexAxis in every override scope", ({ indexAxis }) => {
    for (const fields of [
      { options: { indexAxis } },
      { options: { datasets: { line: { indexAxis } } } },
      { data: { datasets: [{ indexAxis, data: [1] }] } },
    ]) expect(() => parse(fields)).toThrow("Chart indexAxis must be x, y or r.");
  });

  it.each(["x", "y", "r"])("accepts strict %s index axes and custom scale axes", axis => {
    expect(() => parse({ options: { indexAxis: axis } })).not.toThrow();
    expect(() => parse({ options: { scales: { custom: { type: "linear", axis } } } })).not.toThrow();
  });

  it.each([null, false, 1, "X", "custom", [], ["x"], {}].map(axis => ({ axis })))("rejects invalid or coerced scale axis $axis", ({ axis }) => {
    expect(() => parse({ options: { scales: { custom: { type: "linear", axis } } } })).toThrow("Chart scale axis must be x, y or r.");
  });

  it.each(["top", "bottom", "left", "right", "center", "chartArea", { y: 0 }].map(position => ({ position })))("accepts a supported scale position $position", ({ position }) => {
    expect(() => parse({ options: { scales: { x: { type: "linear", axis: "x", position } } } })).not.toThrow();
  });

  it.each([null, false, 1, "Bottom", "custom", [], ["bottom"]].map(position => ({ position })))("rejects invalid or coerced scale position $position", ({ position }) => {
    expect(() => parse({ options: { scales: { x: { type: "linear", position } } } })).toThrow("Unsupported chart scale position.");
  });

  it("does not use a coerced index axis to evade implicit category bounds", () => {
    expect(() => parse({ options: { indexAxis: ["x"], scales: { x: { min: 1e20, max: 1e20 } } } })).toThrow("Chart indexAxis must be x, y or r.");
  });

  it.each(["category", "linear", "logarithmic", "time", "timeseries", "radialLinear"])("accepts built-in %s scales", type => {
    expect(() => parse({ options: { scales: { x: { type } } } })).not.toThrow();
  });

  it.each(["custom", "Time", "", null, false, 1, {}, [], ["time"], ["linear"]].map(type => ({ type })))("rejects unsupported or coerced scale type $type", ({ type }) => {
    expect(() => parse({ options: { scales: { x: { type } } } })).toThrow("Unsupported chart scale type.");
  });

  it.each(["millisecond", "second", "minute", "hour", "day", "week", "month", "quarter", "year"])("accepts known time unit %s", unit => {
    for (const type of ["time", "timeseries"])
      expect(() => parse({ options: { scales: { x: { type, time: { unit, minUnit: unit, round: unit }, ticks: { stepSize: 1 } } } } })).not.toThrow();
  });

  it("allows automatic units and disabled rounding, but not a false minimum unit", () => {
    expect(() => parse({ options: { scales: { x: { type: "time", time: { unit: false, round: false } } } } })).not.toThrow();
    expect(() => parse({ options: { scales: { x: { type: "time", time: { minUnit: false } } } } })).toThrow("Unsupported chart time unit.");
  });

  it.each(["unit", "minUnit", "round"])("rejects invalid or coerced time %s values", key => {
    for (const value of ["bogus", "isoWeek", "", null, true, 1, {}, [], ["day"]])
      expect(() => parse({ options: { scales: { x: { type: "time", time: { [key]: value } } } } })).toThrow("Unsupported chart time unit.");
  });

  it.each(["time", "timeseries"])("requires a positive safe integer step for %s axes", type => {
    for (const stepSize of [1, 2, 10_000, Number.MAX_SAFE_INTEGER])
      expect(() => parse({ options: { scales: { x: { type, ticks: { stepSize } } } } })).not.toThrow();
    for (const stepSize of [0.1, 0.5, 1.5, Number.MAX_SAFE_INTEGER + 1])
      expect(() => parse({ options: { scales: { x: { type, ticks: { stepSize } } } } })).toThrow("Time axis tick stepSize must be a positive whole number.");
  });

  it("rejects the array scale-type bypass of the whole time-step check", () => {
    expect(() => parse({ options: { scales: { x: { type: ["time"], time: { unit: "day" }, ticks: { stepSize: 0.1 } } } } })).toThrow("Unsupported chart scale type.");
  });

  it.each(["time", "timeseries"])("rejects unbounded major ticks for %s even when labels bypass generation", type => {
    expect(() => parse({
      data: { labels: ["2000-01-01", "2100-01-01"], datasets: [{ data: [1, 2] }] },
      options: { scales: { x: { type, time: { unit: "millisecond" }, ticks: { source: "labels", major: { enabled: true } } } } },
    })).toThrow("Automatic major ticks are not supported.");
  });

  it.each(["min", "max"])("bounds numeric category %s while preserving string label bounds", key => {
    for (const value of [0, 9_999, "A", "10000"])
      expect(() => parse({ options: { scales: { x: { type: "category", [key]: value } } } })).not.toThrow();
    for (const value of [-1, 0.5, 10_000, 1e20, null, false, [], {}])
      expect(() => parse({ options: { scales: { x: { type: "category", [key]: value } } } })).toThrow("Numeric category axis limits must be label indices from 0 to 9,999.");
  });

  it.each<[string, Record<string, unknown>]>([
    ["line default X", { options: { scales: { x: { max: 1e20 } } } }],
    ["bar default X", { type: "bar", options: { scales: { x: { max: 1e20 } } } }],
    ["horizontal chart", { type: "bar", options: { indexAxis: "y", scales: { y: { max: 1e20 } } } }],
    ["line dataset defaults", { options: { indexAxis: "x", datasets: { line: { indexAxis: "y" } }, scales: { y: { max: 1e20 } } } }],
    ["bar dataset defaults", { type: "bar", options: { datasets: { bar: { indexAxis: "y" } }, scales: { y: { max: 1e20 } } } }],
    ["individual dataset", { data: { datasets: [{ indexAxis: "y", data: [1] }] }, options: { scales: { y: { max: 1e20 } } } }],
    ["mixed bar dataset", { type: "scatter", data: { datasets: [{ type: "bar", data: [1] }] }, options: { scales: { x: { max: 1e20 } } } }],
    ["chart defaults retained by mixed datasets", { type: "bar", data: { datasets: [{ type: "scatter", data: [1] }] }, options: { scales: { x: { max: 1e20 } } } }],
    ["explicit custom axis", { options: { scales: { categories: { axis: "x", max: 1e20 } } } }],
    ["bottom-positioned custom axis", { options: { scales: { categories: { position: "bottom", max: 1e20 } } } }],
    ["top-positioned custom axis", { options: { scales: { categories: { position: "top", max: 1e20 } } } }],
    ["left-positioned custom axis", { options: { indexAxis: "y", scales: { categories: { position: "left", max: 1e20 } } } }],
    ["right-positioned custom axis", { options: { indexAxis: "y", scales: { categories: { position: "right", max: 1e20 } } } }],
    ["uppercase axis prefix", { options: { scales: { XValues: { max: 1e20 } } } }],
    ["custom X dataset binding", { data: { datasets: [{ xAxisID: "categories", data: [1] }] }, options: { scales: { categories: { max: 1e20 } } } }],
    ["custom Y dataset binding", { data: { datasets: [{ indexAxis: "y", yAxisID: "categories", data: [1] }] }, options: { scales: { categories: { max: 1e20 } } } }],
  ])("does not bypass category bounds through %s", (_name, fields) => {
    expect(() => parse(fields)).toThrow("Numeric category axis limits must be label indices from 0 to 9,999.");
  });

  it("does not impose category index limits on explicit numeric or time axes", () => {
    for (const type of ["linear", "logarithmic", "radialLinear", "time", "timeseries"])
      expect(() => parse({ options: { scales: { x: { type, min: 1e10, max: 1e20 } } } })).not.toThrow();
    expect(() => parse({ type: "scatter", options: { scales: { x: { min: 1e10, max: 1e20 } } } })).not.toThrow();
    expect(() => parse({ options: { scales: { y: { min: 1e10, max: 1e20 } } } })).not.toThrow();
  });
});

describe("chartTitle", () => {
  it("uses a plain text title or joins multiline title text", () => {
    expect(chartTitle(parse({ options: { plugins: { title: { text: "Requests" } } } }))).toBe("Requests");
    expect(chartTitle(parse({ options: { plugins: { title: { text: ["Requests", "by day"] } } } }))).toBe("Requests by day");
    expect(chartTitle(parse({ options: { plugins: { title: { text: "" } } } }))).toBe("Chart");
    expect(chartTitle(parse({ options: { plugins: { title: { text: [" ", ""] } } } }))).toBe("Chart");
  });

  it("falls back when a title is absent", () => {
    expect(chartTitle(parse())).toBe("Chart");
    expect(chartTitle(parse({ options: {} }))).toBe("Chart");
    expect(chartTitle(parse({ options: { plugins: { title: {} } } }))).toBe("Chart");
  });

  it.each([null, 0, false, {}])("falls back for non-text title %j", text => {
    expect(chartTitle(parse({ options: { plugins: { title: { text } } } }))).toBe("Chart");
  });

  it.each([
    { text: [{ toString: "not callable" }] },
    { text: ["Safe text", { toString: null, valueOf: "not callable" }] },
  ])("does not coerce hostile JSON title-array elements $text", ({ text }) => {
    const config = parse({ options: { plugins: { title: { text } } } });
    expect(() => chartTitle(config)).not.toThrow();
    expect(chartTitle(config)).toBe("Chart");
  });
});

describe("chartTable", () => {
  it.each(["line", "bar", "pie", "doughnut", "radar", "polarArea"])("accurately tabulates indexed %s data in dataset order", type => {
    const config = parse({ type, data: {
      labels: ["A", "B"],
      datasets: [{ label: "First", data: [0, null] }, { label: "Second", data: [-1.5, 8] }],
    } });
    expect(chartTable(config)).toEqual({
      headers: ["Series", "Label / X", "Value / Y"],
      rows: [["First", "A", "0"], ["First", "B", "—"], ["Second", "A", "-1.5"], ["Second", "B", "8"]],
    });
  });

  it("uses numeric and multiline labels, then one-based indexes for missing labels", () => {
    const config = parse({ data: {
      labels: [0, ["Room", "North"], ""],
      datasets: [{ data: [2, 3, 4, 5] }, { label: "", data: [6] }],
    } });
    expect(chartTable(config).rows).toEqual([
      ["Series 1", "0", "2"], ["Series 1", "Room / North", "3"],
      ["Series 1", "", "4"], ["Series 1", "4", "5"], ["", "0", "6"],
    ]);
  });

  it("does not fabricate data rows for trailing labels or empty series", () => {
    const config = parse({ data: { labels: ["A", "B", "C"], datasets: [{ data: [] }, { data: [7] }] } });
    expect(chartTable(config).rows).toEqual([["Series 2", "A", "7"]]);
    expect(chartTable(parse({ data: { datasets: [{ data: [] }] } }))).toEqual({
      headers: ["Series", "Label / X", "Value / Y"], rows: [],
    });
  });

  it("keeps floating-range endpoints together and in their original order", () => {
    const config = parse({ type: "bar", data: { labels: ["Low", "Reverse"], datasets: [{ data: [[-3, 8], [7, 2]] }] } });
    expect(chartTable(config).rows).toEqual([["Series 1", "Low", "-3 – 8"], ["Series 1", "Reverse", "7 – 2"]]);
  });

  it.each(["line", "scatter", "bubble"])("tabulates %s coordinate pairs as XY points rather than bar ranges", type => {
    const config = parse({ type, data: { datasets: [{ data: [[3, 8], [0, -2]] }] } });
    expect(chartTable(config).rows).toEqual([["Series 1", "3", "8"], ["Series 1", "0", "-2"]]);
  });

  it("uses XY coordinates instead of indexed labels, preserving zero, timestamps and null Y", () => {
    const config = parse({ type: "scatter", data: {
      labels: ["Ignored", "Also ignored"],
      datasets: [{ label: "XY", data: [{ x: 0, y: 0 }, { x: "2026-05-01T00:00:00Z", y: null }, { x: 1_777_593_600_000, y: -2 }] }],
    } });
    expect(chartTable(config)).toEqual({
      headers: ["Series", "Label / X", "Value / Y"],
      rows: [["XY", "0", "0"], ["XY", "2026-05-01T00:00:00Z", "—"], ["XY", "1777593600000", "-2"]],
    });
  });

  it("adds a global Size column when any series contains a radius, keeping zero and missing sizes distinct", () => {
    const config = parse({ type: "bubble", data: {
      datasets: [
        { label: "Plain", data: [2, null, [-1, 4], { x: 3, y: 4 }] },
        { label: "Bubble", data: [{ x: 0, y: 0, r: 0 }, { x: "Later", y: null, r: 2.5 }] },
      ],
    } });
    expect(chartTable(config)).toEqual({
      headers: ["Series", "Label / X", "Value / Y", "Size"],
      rows: [
        ["Plain", "1", "2", "—"], ["Plain", "2", "—", "—"],
        ["Plain", "-1", "4", "—"], ["Plain", "3", "4", "—"],
        ["Bubble", "0", "0", "0"], ["Bubble", "Later", "—", "2.5"],
      ],
    });
  });

  it("does not mutate the parsed configuration while deriving its title and table", () => {
    const config = parse({ data: { labels: [["A", "B"]], datasets: [{ label: "One", data: [{ x: 1, y: 2, r: 0 }] }] }, options: { plugins: { title: { text: ["A", "B"] } } } });
    const before = JSON.stringify(config);
    chartTitle(config);
    chartTable(config);
    expect(JSON.stringify(config)).toBe(before);
  });
});
