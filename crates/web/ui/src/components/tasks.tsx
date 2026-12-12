import { useEffect, useState } from "react";
import { Popover } from "radix-ui";
import { Ban, CircleCheck, CircleDashed, CircleX, ListTodo, LoaderCircle, X } from "lucide-react";
import { TaskStateKind, type TaskInfo } from "@/gen/bruh/web/v1/web_pb";
import type { Tasks } from "@/lib/chat";
import { formatDuration, toolSummary } from "@/lib/tool-summary";

const open = (task: TaskInfo) =>
  task.state === TaskStateKind.QUEUED || task.state === TaskStateKind.RUNNING;

/** A word for a task's state; a finished one nobody has collected is `ready`. */
export function stateWord(task: TaskInfo): string {
  switch (task.state) {
    case TaskStateKind.QUEUED:
      return "queued";
    case TaskStateKind.RUNNING:
      return "running";
    case TaskStateKind.FINISHED:
      return task.ready ? "ready" : "finished";
    case TaskStateKind.CANCELLED:
      return "cancelled";
    default:
      return "failed";
  }
}

function StateIcon({ task }: { task: TaskInfo }) {
  switch (task.state) {
    case TaskStateKind.QUEUED:
      return <CircleDashed size={14} aria-hidden="true" />;
    case TaskStateKind.RUNNING:
      return <LoaderCircle size={14} className="animate-spin" aria-hidden="true" />;
    case TaskStateKind.FINISHED:
      return <CircleCheck size={14} aria-hidden="true" />;
    case TaskStateKind.CANCELLED:
      return <Ban size={14} aria-hidden="true" />;
    default:
      return <CircleX size={14} aria-hidden="true" />;
  }
}

function parsed(args: string): Record<string, unknown> | null {
  try {
    const value: unknown = JSON.parse(args);
    return value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : null;
  } catch {
    return null;
  }
}

/** What a task was started with, on one line: a command as typed, a script's first line. */
export function taskCommand(task: TaskInfo): string {
  const source = parsed(task.args)?.source;
  if (task.tool === "script" && typeof source === "string") {
    const lines = source.split("\n");
    const first = lines.map(line => line.trim()).find(Boolean) ?? "";
    return `${lines.length} line${lines.length === 1 ? "" : "s"} · ${first}`;
  }
  return toolSummary(task.tool, task.args);
}

/** How long it has run, counting on from when the list came while it is open. */
function elapsed(task: TaskInfo, tasks: Tasks, now: number): string {
  const ms = Number(task.elapsedMs) + (open(task) ? Math.max(0, now - tasks.at) : 0);
  return formatDuration(ms);
}

function TaskDetail({ task }: { task: TaskInfo }) {
  const fields = parsed(task.args);
  const mainKey = fields && (["command", "source"] as const).find(key => typeof fields[key] === "string");
  const rest = fields ? Object.entries(fields).filter(([key]) => key !== mainKey) : [];
  const output = `task ${task.id} · ${task.tool}`;
  return (
    <div className="task-detail">
      {fields === null ? (
        <pre>{task.args}</pre>
      ) : (
        <>
          {mainKey && <pre aria-label={mainKey === "source" ? "Source" : "Command"}>{String(fields[mainKey])}</pre>}
          {rest.length > 0 && (
            <dl>
              {rest.map(([key, value]) => (
                <div key={key}>
                  <dt>{key}</dt>
                  <dd>{typeof value === "string" ? value : JSON.stringify(value)}</dd>
                </div>
              ))}
            </dl>
          )}
        </>
      )}
      {task.argsClipped && <p className="task-note">Long arguments are cut short here.</p>}
      {task.state !== TaskStateKind.RUNNING && (
        <p className="task-note">
          {task.state === TaskStateKind.QUEUED
            ? "Waiting for a free slot to start."
            : task.state === TaskStateKind.CANCELLED
              ? "Cancelled: it has no result."
              : task.ready
                ? `Its result, ${output}, waits for the model to collect it.`
                : `Its result, ${output}, was collected.`}
        </p>
      )}
    </div>
  );
}

/**
 * The root's background tasks: a pill saying how many run, opening a list of
 * every one with its state, time and what started it. Read-only: collecting
 * and cancelling stay with the model.
 */
export function TasksPill({ tasks }: { tasks: Tasks }) {
  const [shown, setShown] = useState(false);
  const [now, setNow] = useState(() => Date.now());
  const running = tasks.list.filter(open).length;
  const ready = tasks.list.filter(task => task.ready).length;
  const ticking = shown && running > 0;
  useEffect(() => {
    if (!ticking) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [ticking]);
  if (tasks.list.length === 0 && tasks.omitted === 0n) return null;
  const total = BigInt(tasks.list.length) + tasks.omitted;
  const summary = `${running} running · ${ready} ready · ${total} in all`;
  return (
    <Popover.Root open={shown} onOpenChange={setShown}>
      <Popover.Trigger asChild>
        <button
          type="button"
          className={`fork-button tasks-pill ${running > 0 ? "is-running" : ready > 0 ? "has-ready" : ""} ${shown ? "is-open" : ""}`}
          aria-label={`Background tasks: ${summary}`}
          title={`Background tasks: ${summary}`}
        >
          {running > 0 ? <LoaderCircle size={15} className="animate-spin" /> : <ListTodo size={15} />}
          <span className="pill-text">
            <span className="pill-label">Tasks</span>
            {(running > 0 || ready > 0) && (
              <>
                <span className="pill-sep"> · </span>
                <span className="pill-count">
                  {running > 0 ? running : ready}
                  {running === 0 && <span className="pill-note"> ready</span>}
                </span>
              </>
            )}
          </span>
        </button>
      </Popover.Trigger>
      <Popover.Portal>
        <Popover.Content
          className="model-popover tasks-popover"
          align="end"
          sideOffset={10}
          collisionPadding={12}
          aria-label="Background tasks"
        >
          <div className="tasks-heading">
            <ListTodo size={16} aria-hidden="true" />
            <strong>Background tasks</strong>
            <span className="tasks-summary">{summary}</span>
            <Popover.Close className="icon-button" aria-label="Close background tasks">
              <X size={16} />
            </Popover.Close>
          </div>
          <div className="tasks-body">
            <ol className="tasks-list">
              {[...tasks.list].reverse().map(task => (
                <li key={String(task.id)} className="task-row" data-state={stateWord(task)}>
                  <details>
                    <summary>
                      <span className="task-state">
                        <StateIcon task={task} />
                        {stateWord(task)}
                      </span>
                      <code className="task-command" title={taskCommand(task)}>{taskCommand(task)}</code>
                      <span className="task-meta">
                        {task.tool} · #{String(task.id)} · {elapsed(task, tasks, now)}
                      </span>
                    </summary>
                    <TaskDetail task={task} />
                  </details>
                </li>
              ))}
            </ol>
            {tasks.omitted > 0n && <p className="task-note">{String(tasks.omitted)} older not shown.</p>}
          </div>
        </Popover.Content>
      </Popover.Portal>
    </Popover.Root>
  );
}
