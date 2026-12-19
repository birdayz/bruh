import { describe, expect, it } from "vitest";
import { TaskOutputStream } from "@/gen/bruh/web/v1/web_pb";
import { MAX_LINES, OutputLog, formatBytes, utf8Length } from "./task-output";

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
    const started = performance.now();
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
    expect(performance.now() - started).toBeLessThan(5_000);
  });

  it("holds one enormous line without breaking it", () => {
    const log = feed(new OutputLog(), [OUT, "x".repeat(2 * 1024 * 1024)], [OUT, "\n"]);
    expect(log.lines).toHaveLength(1);
    expect(log.end).toBe(BigInt(2 * 1024 * 1024 + 1));
  });

  it("counts bytes the way the server does", () => {
    expect(utf8Length("aé€😀")).toBe(1 + 2 + 3 + 4);
    expect(formatBytes(512n)).toBe("512 B");
    expect(formatBytes(1536n)).toBe("1.5 KiB");
    expect(formatBytes(3n * 1024n * 1024n)).toBe("3.0 MiB");
  });
});
