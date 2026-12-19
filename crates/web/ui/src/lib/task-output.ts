import { TaskOutputStream } from "@/gen/bruh/web/v1/web_pb";

export type OutputStream = "out" | "err";

/** A line as a terminal would leave it, or where output was not kept. */
export type OutputLine = { stream: OutputStream; text: string } | { gap: bigint };

/** What to draw: consecutive lines of one stream as one block. */
export type OutputRun = { stream: OutputStream; text: string } | { gap: bigint };

type Chunk = { stream: TaskOutputStream; offset: bigint; text: string };

/** Colours, cursor movement and titles: a terminal's, not text. */
const ESCAPES = /\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]/g;

/** About the most lines kept (a quarter more before trimming); the server keeps about 512 KiB. */
export const MAX_LINES = 20_000;
/** About the most text kept, in UTF-16 units, whatever the lines: a flood without newlines too. */
export const MAX_CHARS = 2_000_000;
/** The longest line kept; a longer one keeps its end. */
export const MAX_LINE = 256 * 1024;
/** The longest escape sequence held back for the rest of it to arrive. */
const MAX_PENDING_ESCAPE = 256;

/** Where `text` ends partway through an escape sequence, the rest yet to come. */
function partialEscape(text: string): number {
  // An OSC runs to its terminator, which may itself be cut (ESC, then \).
  // Only while it can still end: its body so far, perhaps the ESC of its
  // terminator. An ESC that starts something else means it was never one.
  const osc = text.lastIndexOf("\x1b]");
  if (osc >= 0 && text.length - osc <= MAX_PENDING_ESCAPE && /^\x1b\][^\x07\x1b]*\x1b?$/.test(text.slice(osc)))
    return osc;
  const at = text.lastIndexOf("\x1b");
  if (at < 0 || text.length - at > MAX_PENDING_ESCAPE) return -1;
  const tail = text.slice(at);
  if (tail === "\x1b") return at;
  // Only what can still become a CSI: anything else is not one, and shows.
  if (/^\x1b\[[0-?]*[ -/]*$/.test(tail)) return at;
  if (tail.startsWith("\x1b]") && !/^\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/.test(tail)) return at;
  return -1;
}

/** UTF-8 bytes in `text`, as the server counts offsets. */
export function utf8Length(text: string): number {
  let n = 0;
  for (let i = 0; i < text.length; i++) {
    const c = text.charCodeAt(i);
    if (c < 0x80) n += 1;
    else if (c < 0x800) n += 2;
    else if (c >= 0xd800 && c <= 0xdbff && i + 1 < text.length) {
      n += 4;
      i++;
    } else n += 3;
  }
  return n;
}

/**
 * A task's stdout and stderr, interleaved as read, made into lines the way a
 * terminal shows them: a newline ends a line, a carriage return starts it over
 * (a progress bar redrawn in place), escape sequences are dropped. Each stream
 * has its own unfinished line, so a half-written line on one is not split by
 * the other.
 */
export class OutputLog {
  lines: OutputLine[] = [];
  /** Everything received, in bytes: where a resumed stream starts. */
  end = 0n;
  /** Lines dropped from the front past `MAX_LINES`. */
  dropped = 0;
  /** Text kept, in UTF-16 units. */
  chars = 0;
  private open: Partial<Record<OutputStream, { stream: OutputStream; text: string }>> = {};
  private returned: Partial<Record<OutputStream, boolean>> = {};
  /** The start of an escape sequence a read cut off, per stream. */
  private pending: Partial<Record<OutputStream, string>> = {};

  append(chunk: Chunk) {
    // Already seen: a resumed stream starts where the last one ended.
    if (chunk.offset < this.end) return;
    if (chunk.offset > this.end) {
      this.lines.push({ gap: chunk.offset - this.end });
      this.open = {};
      this.returned = {};
      this.pending = {};
    }
    this.end = chunk.offset + BigInt(utf8Length(chunk.text));
    const stream: OutputStream = chunk.stream === TaskOutputStream.STDERR ? "err" : "out";
    let text = (this.pending[stream] ?? "") + chunk.text;
    delete this.pending[stream];
    const cut = partialEscape(text);
    if (cut >= 0) {
      this.pending[stream] = text.slice(cut);
      text = text.slice(0, cut);
    }
    // A stray ESC that starts nothing is dropped; what follows it shows.
    for (const part of text.replace(ESCAPES, "").replaceAll("\x1b", "").split(/(\r\n|\n|\r)/)) {
      if (part === "\n" || part === "\r\n") {
        if (!this.open[stream]) this.lines.push({ stream, text: "" });
        delete this.open[stream];
        this.returned[stream] = false;
      } else if (part === "\r") {
        this.returned[stream] = true;
      } else if (part) {
        let line = this.open[stream];
        if (!line) {
          line = { stream, text: "" };
          this.lines.push(line);
          this.open[stream] = line;
        }
        if (this.returned[stream]) {
          this.chars -= line.text.length;
          line.text = "";
          this.returned[stream] = false;
        }
        line.text += part;
        this.chars += part.length;
        if (line.text.length > MAX_LINE) {
          let end = line.text.slice(-MAX_LINE);
          // Never half a surrogate pair.
          const first = end.charCodeAt(0);
          if (first >= 0xdc00 && first <= 0xdfff) end = end.slice(1);
          const kept = "…" + end;
          this.chars += kept.length - line.text.length;
          line.text = kept;
        }
      }
    }
    // Trimmed in batches: a splice per piece would be quadratic in a flood.
    if (this.lines.length > MAX_LINES + MAX_LINES / 4 || this.chars > MAX_CHARS + MAX_CHARS / 4) this.trim();
  }

  /** Drop the oldest lines until both bounds hold, and forget any of them still being written. */
  private trim() {
    let drop = 0;
    let chars = this.chars;
    while (drop < this.lines.length - 1 && (this.lines.length - drop > MAX_LINES || chars > MAX_CHARS)) {
      const line = this.lines[drop++];
      if (!("gap" in line)) chars -= line.text.length;
    }
    const gone = new Set(this.lines.splice(0, drop));
    this.chars = chars;
    this.dropped += drop;
    for (const stream of ["out", "err"] as const) {
      const line = this.open[stream];
      if (line && gone.has(line)) {
        delete this.open[stream];
        this.returned[stream] = false;
      }
    }
  }

  runs(): OutputRun[] {
    const runs: OutputRun[] = [];
    let texts: string[] = [];
    let stream: OutputStream | null = null;
    const flush = () => {
      if (stream === null) return;
      // A block drops its last newline; an empty last line needs one more.
      const text = texts.join("\n") + (texts[texts.length - 1] === "" ? "\n" : "");
      runs.push({ stream, text });
      texts = [];
      stream = null;
    };
    for (const line of this.lines) {
      if ("gap" in line) {
        flush();
        runs.push(line);
        continue;
      }
      if (line.stream !== stream) flush();
      stream = line.stream;
      texts.push(line.text);
    }
    flush();
    return runs;
  }

  /** Everything as plain text, for copying. */
  text(): string {
    return this.lines.map(line => ("gap" in line ? `… ${line.gap} bytes not kept …` : line.text)).join("\n");
  }
}

/** `n` bytes in the units a person reads. */
export function formatBytes(n: bigint): string {
  const v = Number(n);
  if (v < 1024) return `${v} B`;
  if (v < 1024 * 1024) return `${(v / 1024).toFixed(v < 10 * 1024 ? 1 : 0)} KiB`;
  return `${(v / 1024 / 1024).toFixed(1)} MiB`;
}
