// How a tool call reads in one line, matching the terminal UI's call headings.

const clip = (text: string, chars: number) => {
  const flat = text.replace(/\s*\n\s*/g, " ");
  return [...flat].length <= chars ? flat : [...flat].slice(0, chars).join("") + "…";
};

/** `key=value` pairs: strings bare unless quoting is needed to read them back. */
function pairs(fields: Record<string, unknown>): string {
  return Object.entries(fields)
    .map(([key, value]) => {
      const shown = typeof value === "string" && value !== "" && !/[\s"=]/.test(value)
        ? clip(value, 40)
        : clip(JSON.stringify(value) ?? String(value), 40);
      return `${key}=${shown}`;
    })
    .join(" ");
}

/** A call's arguments as one short line: its command, path or pattern when it has one. */
export function toolSummary(name: string, args: string | undefined): string {
  let value: unknown;
  try { value = JSON.parse(args ?? ""); } catch { return clip(args ?? "", 80); }
  if (!value || typeof value !== "object" || Array.isArray(value)) return clip(args ?? "", 80);
  const fields = value as Record<string, unknown>;
  if (name === "script" && typeof fields.source === "string") {
    const lines = fields.source.split("\n").length;
    return `TypeScript · ${lines} line${lines === 1 ? "" : "s"}`;
  }
  if (name === "tasks" && typeof fields.action === "string")
    return fields.id === undefined ? fields.action : `${fields.action} ${String(fields.id)}`;
  for (const key of ["command", "path", "file", "pattern"])
    if (typeof fields[key] === "string") return clip(fields[key], 100);
  return clip(pairs(fields), 100);
}

/** `340ms`, `2.1s`, `1m03s`: the terminal UI's durations. */
export function formatDuration(ms: number): string {
  if (ms < 1000) return `${Math.round(ms)}ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
  const seconds = Math.floor(ms / 1000);
  return `${Math.floor(seconds / 60)}m${String(seconds % 60).padStart(2, "0")}s`;
}

/** Which calls a bounded list shows, in call order: up to `failures` failed calls wherever they are, then the earliest. */
export function sampleCalls(failedAt: boolean[], rows: number, failures: number): number[] {
  const shown = failedAt.flatMap((failed, index) => (failed ? [index] : [])).slice(0, Math.min(failures, rows));
  for (let index = 0; index < failedAt.length && shown.length < rows; index++)
    if (!shown.includes(index)) shown.push(index);
  return shown.sort((a, b) => a - b);
}
