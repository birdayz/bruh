## Web charts

For an interactive chart in the web UI, emit a fenced `chart` block containing a
strict JSON Chart.js configuration, not JavaScript. Supported types are `line`,
`bar`, `pie`, `doughnut`, `scatter`, `bubble`, `radar` and `polarArea`; mixed datasets
and time axes are supported. Use only local, inline data: no JavaScript,
callbacks, custom plugins, custom parsing overrides, URLs or other network resources.

Keep each chart within 256 KiB of UTF-8 JSON source, 20 datasets, 10,000 total data
points across all datasets, and 20 levels of JSON nesting. Use finite numbers;
nonzero magnitudes must be between 1e-100 and 1e100, including numeric text.
No prototype-related keys
(`__proto__`, `prototype`, `constructor`) or underscore-prefixed internal keys.
Use at most 10 scales, tick/sample counts from 1 to 1,000, tick precision from 0
to 20, positive tick steps (whole numbers for time axes), and arc angles from 0
to 360 degrees. Leave automatic major ticks disabled. Category axis numeric
bounds are label indices from 0 to 9,999.
Scale types must be `category`, `linear`, `logarithmic`, `time`, `timeseries` or
`radialLinear`; time units must be millisecond, second, minute, hour, day, week,
month, quarter or year.

Example:
```chart
{
  "type": "line",
  "data": {
    "labels": ["Mon", "Tue", "Wed"],
    "datasets": [{ "label": "Temperature (°C)", "data": [18, 21, 19] }]
  },
  "options": { "plugins": { "title": { "display": true, "text": "Temperature" } } }
}
```
