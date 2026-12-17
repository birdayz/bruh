/**
 * The session panel's published part (docs/specs/panel.md): what agents
 * publish from `script` to keep the human posted, as data rather than markup.
 *
 * Each agent owns the sections it publishes, by id; publishing the same id
 * again replaces that section. The web client draws them as cards, the
 * terminal as text (`panelText` sketches how). A closed vocabulary of
 * blocks keeps both renderers honest: nothing here is HTML, a URL to load or
 * code to run.
 *
 *     await panel.set({ id: "plan", title: "Release 0.14", blocks: [
 *       { type: "checklist", items: [{ text: "Bump versions", state: "done" }] },
 *       { type: "progress", label: "Tests", value: 142, max: 180 },
 *     ]});
 *     await panel.remove("plan");
 */
export type Tone = "neutral" | "good" | "warn" | "bad" | "info";
export type StepState = "todo" | "doing" | "done" | "failed" | "skipped";

export type PanelBlock =
  /** Where a plan stands: the one thing most worth a glance. */
  | { type: "checklist"; items: { text: string; state: StepState; note?: string }[] }
  /** A count towards a known end. */
  | { type: "progress"; label: string; value: number; max: number; note?: string; tone?: Tone }
  /** A few numbers side by side. */
  | { type: "stats"; items: { label: string; value: string; tone?: Tone }[] }
  /** Label and value rows: a branch, a PR, a deadline. */
  | { type: "fields"; rows: { label: string; value: string; tone?: Tone; mono?: boolean }[] }
  /** Findings, risks, questions: one line each, with an optional tone. */
  | { type: "list"; items: { text: string; tone?: Tone; note?: string }[] }
  /** A short paragraph. Only **bold** and `code` are understood. */
  | { type: "text"; text: string }
  | { type: "table"; columns: string[]; rows: string[][]; align?: ("left" | "right")[] }
  /** A published widget, with `data` as its input. The web client only. */
  | { type: "widget"; id: string; data: Record<string, unknown>; title?: string };

export type PanelSection = {
  id: string;
  title: string;
  /** The agent that published it; set by the host, not the model. */
  agent: string;
  /** When it was last published, ms since the epoch; set by the host. */
  updatedAt: number;
  /** A one-line state beside the title. */
  badge?: { text: string; tone?: Tone };
  blocks: PanelBlock[];
};

export type PanelDoc = { sections: PanelSection[] };

/**
 * The panel as the host sends it (`Panel.sections_json`): every section, with
 * `updated_at` in Unix milliseconds. The host validated each against the
 * `panel.set` schema; anything else here is dropped rather than drawn.
 */
export function parsePanel(json: string | undefined): PanelDoc {
  let raw: unknown;
  try {
    raw = JSON.parse(json || "[]");
  } catch {
    return { sections: [] };
  }
  if (!Array.isArray(raw)) return { sections: [] };
  const sections: PanelSection[] = [];
  for (const s of raw as Record<string, unknown>[]) {
    if (!s || typeof s.id !== "string" || typeof s.agent !== "string" || typeof s.title !== "string" || !Array.isArray(s.blocks)) continue;
    const badge = s.badge as PanelSection["badge"] | undefined;
    sections.push({
      id: s.id,
      agent: s.agent,
      title: s.title,
      updatedAt: Number(s.updated_at) || 0,
      badge: badge && typeof badge.text === "string" ? badge : undefined,
      blocks: (s.blocks as PanelBlock[]).filter((block) => KNOWN.has(block?.type)),
    });
  }
  return { sections };
}

const KNOWN = new Set<string>(["checklist", "progress", "stats", "fields", "list", "text", "table", "widget"]);

const MARK: Record<StepState, string> = { todo: "○", doing: "◐", done: "✓", failed: "✗", skipped: "–" };

const pad = (s: string, n: number) => (s.length >= n ? s.slice(0, n) : s + " ".repeat(n - s.length));
const cut = (s: string, n: number) => (s.length > n ? s.slice(0, Math.max(0, n - 1)) + "…" : s);

/** A bar of `width` cells, eighths included. */
export function textBar(value: number, max: number, width: number): string {
  const share = max > 0 ? Math.min(1, Math.max(0, value / max)) : 0;
  const eighths = Math.round(share * width * 8);
  const full = Math.floor(eighths / 8);
  const part = eighths % 8;
  return "█".repeat(full) + (part ? "▏▎▍▌▋▊▉"[part - 1] : "") + "░".repeat(width - full - (part ? 1 : 0));
}

/**
 * How the terminal might draw the same data, in `width` columns. A sketch
 * for discussion: the TUI would do this in Rust, with its own colours.
 */
export function panelText(doc: PanelDoc, width = 44, now = Date.now()): string {
  const lines: string[] = [];
  for (const section of doc.sections) {
    const meta = ` ${section.agent} · ${ago(section.updatedAt, now)}`;
    const badge = section.badge ? ` [${section.badge.text}]` : "";
    const head = `── ${cut(section.title, Math.max(6, width - meta.length - badge.length - 6))}${badge} `;
    lines.push(head + "─".repeat(Math.max(1, width - head.length - meta.length)) + meta);
    for (const block of section.blocks) {
      switch (block.type) {
        case "checklist":
          for (const item of block.items)
            lines.push(cut(` ${MARK[item.state]} ${item.text}${item.note ? `  ${item.note}` : ""}`, width));
          break;
        case "progress": {
          const tail = ` ${block.value}/${block.max}`;
          const label = pad(block.label, 10);
          lines.push(` ${label} ${textBar(block.value, block.max, Math.max(4, width - label.length - tail.length - 2))}${tail}`);
          if (block.note) lines.push(cut(`   ${block.note}`, width));
          break;
        }
        case "stats":
          lines.push(cut(" " + block.items.map((s) => `${s.label} ${s.value}`).join("  ·  "), width));
          break;
        case "fields": {
          const w = Math.max(...block.rows.map((r) => r.label.length));
          for (const row of block.rows) lines.push(cut(` ${pad(row.label, w)}  ${row.value}`, width));
          break;
        }
        case "list":
          for (const item of block.items)
            lines.push(cut(` ${item.tone === "bad" ? "!" : item.tone === "warn" ? "?" : item.tone === "good" ? "+" : "·"} ${plain(item.text)}${item.note ? `  ${item.note}` : ""}`, width));
          break;
        case "text":
          for (const line of wrap(plain(block.text), width - 2)) lines.push(" " + line);
          break;
        case "widget":
          lines.push(cut(` [widget${block.title ? `: ${block.title}` : ""}]`, width));
          break;
        case "table": {
          const widths = block.columns.map((c, i) => Math.max(c.length, ...block.rows.map((r) => (r[i] ?? "").length)));
          const row = (cells: string[]) => " " + cells.map((c, i) => block.align?.[i] === "right" ? c.padStart(widths[i]) : pad(c, widths[i])).join("  ");
          lines.push(cut(row(block.columns), width));
          for (const r of block.rows) lines.push(cut(row(r), width));
          break;
        }
      }
    }
    lines.push("");
  }
  return lines.join("\n").trimEnd();
}

/** The terminal shows emphasis its own way; here, none. */
const plain = (text: string) => text.replace(/\*\*|`/g, "");

function wrap(text: string, width: number): string[] {
  const out: string[] = [];
  let line = "";
  for (const word of text.split(/\s+/)) {
    if (line && line.length + word.length + 1 > width) {
      out.push(line);
      line = word;
    } else line = line ? `${line} ${word}` : word;
  }
  if (line) out.push(line);
  return out;
}

/** "now", "40s", "3m", "2h": how long ago, in a few characters. */
export function ago(at: number, now = Date.now()): string {
  const s = Math.max(0, Math.round((now - at) / 1000));
  if (s < 5) return "now";
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  return `${Math.floor(s / 3600)}h`;
}

/** "42s", "3m 05s", "1h 12m": a running time. */
export function clock(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m ${String(s % 60).padStart(2, "0")}s`;
  return `${Math.floor(s / 3600)}h ${String(Math.floor(s / 60) % 60).padStart(2, "0")}m`;
}
