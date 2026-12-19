// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create } from "@bufbuild/protobuf";
import { TaskInfoSchema, TaskOutputStream, TaskStateKind, type WatchTaskOutputRequest } from "@/gen/bruh/web/v1/web_pb";
import { client } from "@/lib/rpc";
import type { Tasks } from "@/lib/chat";
import { TasksSection, taskCommand } from "./tasks";

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.restoreAllMocks();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

const task = (id: bigint, tool: string, args: unknown, state: TaskStateKind, extra: { ready?: boolean; elapsedMs?: bigint } = {}) =>
  create(TaskInfoSchema, { id, tool, args: JSON.stringify(args), state, elapsedMs: extra.elapsedMs ?? 1_000n, ready: extra.ready ?? false });

const tasks = (at: number): Tasks => ({
  list: [
    task(1n, "bash", { command: "cargo build --release", background: true }, TaskStateKind.FINISHED, { ready: true, elapsedMs: 63_000n }),
    task(2n, "bash", { command: "npm run dev", background: true, timeout_ms: 3_600_000 }, TaskStateKind.RUNNING, { elapsedMs: 5_000n }),
    task(3n, "script", { source: "\nconst r = await bash.text('make');\nreturn r;", background: true }, TaskStateKind.CANCELLED),
  ],
  omitted: 2n,
  at,
});

/** A stream the test feeds by hand, standing in for the host's. */
function fakeStream() {
  const queue: unknown[] = [];
  let wake = () => {};
  const requests: WatchTaskOutputRequest[] = [];
  vi.spyOn(client, "watchTaskOutput").mockImplementation(((request: WatchTaskOutputRequest, options?: { signal?: AbortSignal }) => {
    requests.push(request);
    return (async function* () {
      while (!options?.signal?.aborted) {
        while (queue.length) {
          const next = queue.shift() as { ended?: boolean };
          yield next;
          if (next.ended) return;
        }
        await new Promise<void>(resolve => (wake = resolve));
      }
    })();
  }) as unknown as typeof client.watchTaskOutput);
  return {
    requests,
    push: async (message: unknown) => {
      queue.push(message);
      await act(async () => {
        wake();
        await new Promise(resolve => setTimeout(resolve, 0));
      });
    },
  };
}

it("says nothing until a task starts", async () => {
  await act(async () => root.render(<TasksSection tasks={{ list: [], omitted: 0n, at: 0 }} conversationId="c" />));
  expect(container.innerHTML).toBe("");
});

it("lists every task newest first with what started it, and folds", async () => {
  vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
  vi.setSystemTime(100_000);
  await act(async () => root.render(<TasksSection tasks={tasks(100_000)} conversationId="c" />));
  expect(container.querySelector(".sp-counts")?.textContent).toBe("5 · 1 running · 1 ready");
  const rows = [...container.querySelectorAll(".task-row")];
  expect(rows.map(row => row.getAttribute("data-state"))).toEqual(["cancelled", "running", "ready"]);
  expect(rows[0].querySelector(".task-command")?.textContent).toBe("3 lines · const r = await bash.text('make');");
  expect(rows[1].querySelector(".task-command")?.textContent).toBe("npm run dev");
  expect(rows[1].querySelector(".task-meta")?.textContent).toBe("running · bash · #2 · 5.0s");
  expect(rows[2].querySelector(".task-meta")?.textContent).toBe("ready · bash · #1 · 1m03s");
  expect(container.textContent).toContain("2 older not shown.");

  // An open task's time goes on from when the list came; an ended one's does not.
  await act(async () => vi.advanceTimersByTime(3_000));
  expect(rows[1].querySelector(".task-meta")?.textContent).toBe("running · bash · #2 · 8.0s");
  expect(rows[2].querySelector(".task-meta")?.textContent).toBe("ready · bash · #1 · 1m03s");

  await act(async () => container.querySelector<HTMLButtonElement>(".sp-section-head")!.click());
  expect(container.querySelector(".task-row")).toBeNull();
});

it("opens a task to its command and its output, streamed from the start to the end", async () => {
  const stream = fakeStream();
  await act(async () => root.render(<TasksSection tasks={tasks(Date.now())} conversationId="conv" />));
  const row = () => container.querySelectorAll(".task-row")[1];
  await act(async () => row().querySelector<HTMLButtonElement>(".task-summary")!.click());
  // The command once, whole, where its line was; the other options below.
  expect(row().querySelector(".task-command")?.textContent).toBe("npm run dev");
  expect(row().querySelectorAll("pre")).toHaveLength(0);
  expect(row().querySelector("dl")?.textContent).toBe("backgroundtruetimeout_ms3600000");
  expect(stream.requests).toHaveLength(1);
  expect(stream.requests[0]).toMatchObject({ conversationId: "conv", taskId: 2n, from: 0n });

  await stream.push({ chunks: [{ stream: TaskOutputStream.STDOUT, offset: 0n, text: "vite v6\nready in " }], end: 17n });
  await stream.push({ chunks: [{ stream: TaskOutputStream.STDERR, offset: 17n, text: "warn: port busy\n" }], end: 33n });
  await stream.push({ chunks: [{ stream: TaskOutputStream.STDOUT, offset: 33n, text: "300ms\n" }], end: 39n, ended: true });
  const runs = [...row().querySelectorAll(".task-output-run")].map(run => [run.className, run.textContent]);
  expect(runs).toEqual([
    ["task-output-run out", "vite v6\nready in 300ms"],
    ["task-output-run err", "warn: port busy"],
  ]);
  expect(row().querySelector(".task-output-foot")).toBeNull();

  // Closed, it stops watching.
  await act(async () => row().querySelector<HTMLButtonElement>(".task-summary")!.click());
  expect(row().querySelector(".task-output")).toBeNull();
});

it("draws massive output bounded and follows its end", async () => {
  const stream = fakeStream();
  await act(async () => root.render(<TasksSection tasks={tasks(Date.now())} conversationId="conv" />));
  const row = () => container.querySelectorAll(".task-row")[1];
  await act(async () => row().querySelector<HTMLButtonElement>(".task-summary")!.click());
  // The host's head, a gap, then a long tail arriving in many messages.
  const head = Array.from({ length: 2_000 }, (_, i) => `head ${i}\n`).join("");
  let offset = 0n;
  const chunk = (stream: TaskOutputStream, text: string) => {
    const c = { stream, offset, text };
    offset += BigInt(new TextEncoder().encode(text).length);
    return c;
  };
  await stream.push({ chunks: [chunk(TaskOutputStream.STDOUT, head)], end: offset });
  offset += 10_000_000n;
  for (let m = 0; m < 20; m++) {
    const chunks = [];
    for (let i = 0; i < 1_000; i++) {
      const n = m * 1_000 + i;
      chunks.push(chunk(n % 50 === 0 ? TaskOutputStream.STDERR : TaskOutputStream.STDOUT, `tail ${n}\n`));
    }
    await stream.push({ chunks, end: offset });
  }
  const body = row().querySelector(".task-output-body")!;
  expect(body.querySelector(".task-output-gap")?.textContent).toMatch(/not shown|not kept/);
  expect(body.textContent).toContain("tail 19999");
  expect(body.querySelectorAll(".task-output-run.err").length).toBeGreaterThan(100);
});

it("says when a finished task had no output, and nothing about its result", async () => {
  const stream = fakeStream();
  await act(async () => root.render(<TasksSection tasks={tasks(Date.now())} conversationId="conv" />));
  const rows = () => container.querySelectorAll(".task-row");
  await act(async () => rows()[2].querySelector<HTMLButtonElement>(".task-summary")!.click());
  await stream.push({ chunks: [], end: 0n, ended: true });
  expect(rows()[2].querySelector(".task-output-empty")?.textContent).toBe("(no output)");
  expect(rows()[2].querySelector(".task-note")).toBeNull();
});

it("opens a script to its whole source in place of its first line", async () => {
  fakeStream();
  await act(async () => root.render(<TasksSection tasks={tasks(Date.now())} conversationId="conv" />));
  const row = () => container.querySelectorAll(".task-row")[0];
  await act(async () => row().querySelector<HTMLButtonElement>(".task-summary")!.click());
  expect(row().querySelectorAll(".task-command")).toHaveLength(1);
  expect(row().querySelector(".task-command")?.textContent).toBe("const r = await bash.text('make');\nreturn r;");
});

it("opens one task at a time, and watches nothing while the panel is hidden", async () => {
  const stream = fakeStream();
  const render = (shown: boolean) => root.render(<TasksSection tasks={tasks(Date.now())} conversationId="conv" shown={shown} />);
  await act(async () => render(true));
  const summaries = () => [...container.querySelectorAll<HTMLButtonElement>(".task-summary")];
  await act(async () => summaries()[1].click());
  await act(async () => summaries()[2].click());
  expect(summaries().map(s => s.getAttribute("aria-expanded"))).toEqual(["false", "false", "true"]);
  expect(container.querySelectorAll(".task-output")).toHaveLength(1);
  expect(stream.requests.map(r => r.taskId)).toEqual([2n, 1n]);

  await act(async () => render(false));
  expect(container.querySelector(".task-output")).toBeNull();
  await act(async () => render(true));
  expect(stream.requests.map(r => r.taskId)).toEqual([2n, 1n, 1n]);
});

it("shows arguments that are not JSON as they came", () => {
  const clipped = create(TaskInfoSchema, { id: 4n, tool: "bash", args: '{"command":"echo hi…', argsClipped: true, state: TaskStateKind.RUNNING });
  expect(taskCommand(clipped)).toBe('{"command":"echo hi…');
  expect(taskCommand(task(5n, "read", { path: "src/main.rs" }, TaskStateKind.QUEUED))).toBe("src/main.rs");
});
