// @vitest-environment jsdom
import { act, type HTMLAttributes, type PropsWithChildren, type ReactElement } from "react";

// Our list, not Radix's portal geometry (jsdom has no layout).
vi.mock("radix-ui", async original => {
  const actual = await original<typeof import("radix-ui")>();
  const { cloneElement, createContext, useContext } = await import("react");
  const Open = createContext({ open: false, onOpenChange: (_open: boolean) => {} });
  return { ...actual, Popover: {
    Root: ({ children, open, onOpenChange }: PropsWithChildren<{ open: boolean; onOpenChange: (open: boolean) => void }>) => <Open.Provider value={{ open, onOpenChange }}>{children}</Open.Provider>,
    Trigger: ({ children }: { children: ReactElement<{ onClick: () => void }> }) => {
      const { open, onOpenChange } = useContext(Open);
      return cloneElement(children, { onClick: () => onOpenChange(!open) });
    },
    Portal: ({ children }: PropsWithChildren) => useContext(Open).open ? children : null,
    Content: ({ children, className, "aria-label": label }: PropsWithChildren<HTMLAttributes<HTMLDivElement>>) => <div className={className} aria-label={label}>{children}</div>,
    Close: ({ children, ...props }: PropsWithChildren<HTMLAttributes<HTMLButtonElement>>) => {
      const { onOpenChange } = useContext(Open);
      return <button {...props} onClick={() => onOpenChange(false)}>{children}</button>;
    },
  } };
});
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { create } from "@bufbuild/protobuf";
import { TaskInfoSchema, TaskStateKind } from "@/gen/bruh/web/v1/web_pb";
import type { Tasks } from "@/lib/chat";
import { TasksPill, taskCommand } from "./tasks";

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

it("says nothing until a task starts", async () => {
  await act(async () => root.render(<TasksPill tasks={{ list: [], omitted: 0n, at: 0 }} />));
  expect(container.innerHTML).toBe("");
});

it("counts running tasks and lists every one newest first with what started it", async () => {
  vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
  vi.setSystemTime(100_000);
  await act(async () => root.render(<TasksPill tasks={tasks(100_000)} />));
  const pill = container.querySelector<HTMLButtonElement>(".tasks-pill")!;
  expect(pill.textContent).toBe("Tasks · 1");
  expect(pill.title).toBe("Background tasks: 1 running · 1 ready · 5 in all");
  expect(container.querySelector(".tasks-popover")).toBeNull();

  await act(async () => pill.click());
  const rows = [...container.querySelectorAll(".task-row")];
  expect(rows.map(row => row.getAttribute("data-state"))).toEqual(["cancelled", "running", "ready"]);
  expect(rows[0].querySelector(".task-command")?.textContent).toBe("3 lines · const r = await bash.text('make');");
  expect(rows[1].querySelector(".task-command")?.textContent).toBe("npm run dev");
  expect(rows[1].querySelector(".task-meta")?.textContent).toBe("bash · #2 · 5.0s");
  expect(rows[2].querySelector(".task-meta")?.textContent).toBe("bash · #1 · 1m03s");
  expect(container.textContent).toContain("2 older not shown.");

  // An open task's time goes on from when the list came; an ended one's does not.
  await act(async () => vi.advanceTimersByTime(3_000));
  expect(rows[1].querySelector(".task-meta")?.textContent).toBe("bash · #2 · 8.0s");
  expect(rows[2].querySelector(".task-meta")?.textContent).toBe("bash · #1 · 1m03s");

  // Opened, a task shows its command whole and its other options.
  const running = rows[1].querySelector(".task-detail")!;
  expect(running.querySelector("pre[aria-label=Command]")?.textContent).toBe("npm run dev");
  expect(running.querySelector("dl")?.textContent).toBe("backgroundtruetimeout_ms3600000");
  expect(rows[0].querySelector("pre[aria-label=Source]")?.textContent).toContain("return r;");
  expect(rows[0].querySelector(".task-note")?.textContent).toBe("Cancelled: it has no result.");
  expect(rows[2].querySelector(".task-note")?.textContent).toBe("Its result, task 1 · bash, waits for the model to collect it.");

  await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='Close background tasks']")!.click());
  expect(container.querySelector(".tasks-popover")).toBeNull();
});

it("shows arguments that are not JSON as they came", () => {
  const clipped = create(TaskInfoSchema, { id: 4n, tool: "bash", args: '{"command":"echo hi…', argsClipped: true, state: TaskStateKind.RUNNING });
  expect(taskCommand(clipped)).toBe('{"command":"echo hi…');
  expect(taskCommand(task(5n, "read", { path: "src/main.rs" }, TaskStateKind.QUEUED))).toBe("src/main.rs");
});
