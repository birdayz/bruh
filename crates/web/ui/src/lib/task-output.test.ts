import { describe, expect, it } from "vitest";
import { TaskOutputStream } from "@/gen/bruh/web/v1/web_pb";
import { MAX_CHARS, MAX_LINE, MAX_LINES, OutputLog, formatBytes, utf8Length } from "./task-output";

const OUT = TaskOutputStream.STDOUT;
const ERR = TaskOutputStream.STDERR;

function feed(log: OutputLog, ...pieces: [TaskOutputStream, string][]) {
  for (const [stream, text] of pieces) log.append({ stream, offset: log.end, text });
  return log;
}

describe("OutputLog", () => {
  it("makes lines per stream and runs of one stream", () => {
    const log = feed(new OutputLog(), [OUT, "compiling a\ncompil"], [ERR, "warning: x\n"], [OUT, "ing b\n"]);
    expect(log.lines).toEqual([
      { stream: "out", text: "compiling a" },
      { stream: "out", text: "compiling b" },
      { stream: "err", text: "warning: x" },
    ]);
    expect(log.runs()).toEqual([
      { stream: "out", text: "compiling a\ncompiling b" },
      { stream: "err", text: "warning: x" },
    ]);
    expect(log.end).toBe(35n);
  });

  it("redraws a line after a carriage return, across chunks, and drops escapes", () => {
    const log = feed(new OutputLog(), [OUT, "\x1b[32m 10%\x1b[0m\r"], [OUT, " 50%\r100%\r"], [OUT, "\ndone\r\n"]);
    expect(log.lines).toEqual([
      { stream: "out", text: "100%" },
      { stream: "out", text: "done" },
    ]);
  });

  it("keeps empty lines", () => {
    const log = feed(new OutputLog(), [OUT, "a\n\n"]);
    expect(log.lines).toEqual([{ stream: "out", text: "a" }, { stream: "out", text: "" }]);
    expect(log.runs()).toEqual([{ stream: "out", text: "a\n\n" }]);
  });

  it("marks output that was not kept and ignores what it already has", () => {
    const log = new OutputLog();
    log.append({ stream: OUT, offset: 0n, text: "head\n" });
    log.append({ stream: OUT, offset: 0n, text: "head\n" });
    log.append({ stream: OUT, offset: 105n, text: "tail\n" });
    expect(log.runs()).toEqual([{ stream: "out", text: "head" }, { gap: 100n }, { stream: "out", text: "tail" }]);
    expect(log.text()).toBe("head\n… 100 bytes not kept …\ntail");
  });

  it("interleaves the streams line by line in the order the lines began", () => {
    const log = feed(new OutputLog(), [OUT, "a1\n"], [ERR, "e1\n"], [OUT, "a2\n"], [ERR, "e2 part"], [OUT, "a3\n"], [ERR, " done\n"], [OUT, "a4\n"]);
    expect(log.lines.map(line => ("gap" in line ? "gap" : `${line.stream}:${line.text}`))).toEqual([
      "out:a1", "err:e1", "out:a2", "err:e2 part done", "out:a3", "out:a4",
    ]);
    expect(log.runs().map(run => ("gap" in run ? "gap" : run.stream))).toEqual(["out", "err", "out", "err", "out"]);
  });

  it("stays bounded through massive output, keeping the newest lines", () => {
    const log = new OutputLog();
    // 3 MiB in 64 KiB reads, a stderr line every tenth: more than the server ever keeps.
    let n = 0;
    for (let read = 0; read < 48; read++) {
      let out = "";
      for (let size = 0; size < 64 * 1024; size += 27) {
        n++;
        out += `line ${String(n).padStart(7, "0")} of the build\n`;
        if (n % 10 === 0) {
          log.append({ stream: OUT, offset: log.end, text: out });
          log.append({ stream: ERR, offset: log.end, text: `warning ${n}\n` });
          out = "";
        }
      }
      log.append({ stream: OUT, offset: log.end, text: out });
    }
    expect(log.lines.length).toBeGreaterThanOrEqual(MAX_LINES);
    expect(log.lines.length).toBeLessThanOrEqual(MAX_LINES + MAX_LINES / 4);
    expect(log.dropped).toBeGreaterThan(0);
    const last = log.lines[log.lines.length - 1];
    expect("gap" in last ? "" : last.text).toMatch(new RegExp(`^(line 0*${n} of the build|warning ${n})$`));
    const runs = log.runs();
    expect(runs.some(run => !("gap" in run) && run.stream === "err")).toBe(true);
  });

  it("bounds a flood without newlines by its end", () => {
    const log = new OutputLog();
    for (let i = 0; i < 100; i++) log.append({ stream: OUT, offset: log.end, text: "x".repeat(64 * 1024) });
    log.append({ stream: OUT, offset: log.end, text: "END\n" });
    expect(log.lines).toHaveLength(1);
    const line = log.lines[0];
    expect("gap" in line ? "" : line.text).toMatch(/^….*END$/);
    expect(log.chars).toBeLessThanOrEqual(MAX_LINE + 1);
    expect(log.end).toBe(BigInt(100 * 64 * 1024 + 4));
  });

  it("holds back only what can still become an escape sequence", () => {
    const log = feed(new OutputLog(), [ERR, "\x1b[\nfailed\n"]);
    expect(log.lines.map(line => ("gap" in line ? "" : line.text))).toEqual(["[", "failed"]);
    // An OSC that a CSI interrupts was never one: what follows shows.
    const osc = feed(new OutputLog(), [ERR, "\x1b]0;title"], [ERR, "\x1b[31mfailed\x1b[0m\n"]);
    expect(osc.text()).toContain("failed");
  });

  it("cuts a long line's start on a character, never half of one", () => {
    const log = new OutputLog();
    // An emoji is two UTF-16 units: cut at MAX_LINE from the end, one splits.
    log.append({ stream: OUT, offset: 0n, text: "😀".repeat(MAX_LINE / 2) + "x" });
    const line = log.lines[0];
    const text = "gap" in line ? "" : line.text;
    expect(text.startsWith("…😀")).toBe(true);
    expect(/[\udc00-\udfff]/.test(text.charAt(1))).toBe(false);
  });

  it("bounds kept text across many long lines", () => {
    const log = new OutputLog();
    for (let i = 0; i < 40; i++) log.append({ stream: OUT, offset: log.end, text: `${i} ${"y".repeat(200_000)}\n` });
    expect(log.chars).toBeLessThanOrEqual(MAX_CHARS + MAX_CHARS / 4);
    const last = log.lines[log.lines.length - 1];
    expect("gap" in last ? "" : last.text.slice(0, 3)).toBe("39 ");
  });

  it("keeps writing a line that started before a trim, as a new line", () => {
    const log = feed(new OutputLog(), [ERR, "slow stderr line, "]);
    for (let i = 0; i < MAX_LINES + MAX_LINES / 4 + 1; i++) log.append({ stream: OUT, offset: log.end, text: `${i}\n` });
    feed(log, [ERR, "finished\n"]);
    const last = log.lines[log.lines.length - 1];
    expect(last).toEqual({ stream: "err", text: "finished" });
  });

  it("drops an escape sequence a read cut in two", () => {
    const log = feed(new OutputLog(), [OUT, "red \x1b[3"], [ERR, "other\n"], [OUT, "1mtext\x1b"], [OUT, "[0m done\n"], [OUT, "title \x1b]0;ti"], [OUT, "tle\x07ok\n"], [OUT, "osc \x1b]2;name\x1b"], [OUT, "\\end\n"]);
    expect(log.lines).toEqual([
      { stream: "out", text: "red text done" },
      { stream: "err", text: "other" },
      { stream: "out", text: "title ok" },
      { stream: "out", text: "osc end" },
    ]);
    expect(log.text()).not.toContain("\x1b");
  });

  it("counts bytes the way the server does", () => {
    expect(utf8Length("aé€😀")).toBe(1 + 2 + 3 + 4);
    expect(formatBytes(512n)).toBe("512 B");
    expect(formatBytes(1536n)).toBe("1.5 KiB");
    expect(formatBytes(3n * 1024n * 1024n)).toBe("3.0 MiB");
  });
});
