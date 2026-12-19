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
  private open: Partial<Record<OutputStream, { stream: OutputStream; text: string }>> = {};
  private returned: Partial<Record<OutputStream, boolean>> = {};

  append(chunk: Chunk) {
    // Already seen: a resumed stream starts where the last one ended.
    if (chunk.offset < this.end) return;
    if (chunk.offset > this.end) {
      this.lines.push({ gap: chunk.offset - this.end });
      this.open = {};
      this.returned = {};
    }
    this.end = chunk.offset + BigInt(utf8Length(chunk.text));
    const stream: OutputStream = chunk.stream === TaskOutputStream.STDERR ? "err" : "out";
    for (const part of chunk.text.replace(ESCAPES, "").split(/(\r\n|\n|\r)/)) {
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
          line.text = "";
          this.returned[stream] = false;
        }
        line.text += part;
      }
    }
    // Trimmed in batches: a splice per piece would be quadratic in a flood.
    if (this.lines.length > MAX_LINES + MAX_LINES / 4) {
      const drop = this.lines.length - MAX_LINES;
      this.lines.splice(0, drop);
      this.dropped += drop;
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
