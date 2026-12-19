import { memo, useEffect, useLayoutEffect, useReducer, useRef, useState } from "react";
import { Ban, Check, ChevronDown, CircleCheck, CircleDashed, CircleX, Copy, LoaderCircle } from "lucide-react";
import { TaskStateKind, type TaskInfo } from "@/gen/bruh/web/v1/web_pb";
import type { Tasks } from "@/lib/chat";
import { copyText } from "@/lib/clipboard";
import { client, Code, errorMessage, isCode } from "@/lib/rpc";
import { OutputLog, formatBytes, type OutputRun } from "@/lib/task-output";
import { formatDuration, toolSummary } from "@/lib/tool-summary";

const isOpen = (task: TaskInfo) =>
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

/** What it was started with, whole: a command or source as written, else the raw arguments. */
export function fullCommand(task: TaskInfo): string {
  const fields = parsed(task.args);
  const main = fields && (["command", "source"] as const).map(key => fields[key]).find(value => typeof value === "string");
  // Blank lines around a script are the model's formatting, not its source.
  return typeof main === "string" ? main.replace(/^\s*\n|\s+$/g, "") : fields ? taskCommand(task) : task.args;
}

/** How long it has run, counting on from when the list came while it is open. */
function elapsed(task: TaskInfo, tasks: Tasks, now: number): string {
  const ms = Number(task.elapsedMs) + (isOpen(task) ? Math.max(0, now - tasks.at) : 0);
  return formatDuration(ms);
}

/** Where the stream is: what the output's foot says. */
type Watching = { kind: "loading" } | { kind: "live" } | { kind: "ended" } | { kind: "failed"; error: string };

const Run = memo(function Run({ run }: { run: OutputRun }) {
  if ("gap" in run)
    return <div className="task-output-gap">… {formatBytes(run.gap)} not kept …</div>;
  return <div className={`task-output-run ${run.stream}`}>{run.text}</div>;
});

const wait = (ms: number, signal: AbortSignal) =>
  new Promise<void>(resolve => {
    const timer = setTimeout(resolve, ms);
    signal.addEventListener("abort", () => (clearTimeout(timer), resolve()), { once: true });
  });

/**
 * A task's stdout and stderr from the start, streamed while it is open: what
 * the host kept so far, then each piece as it is written, stderr in its own
 * colour. Follows the end unless scrolled up.
 */
export function TaskOutput({ conversationId, taskId }: { conversationId: string; taskId: bigint }) {
  const log = useRef(new OutputLog());
  const [, redraw] = useReducer((n: number) => n + 1, 0);
  const [watching, setWatching] = useState<Watching>({ kind: "loading" });
  const [copied, setCopied] = useState(false);
  const box = useRef<HTMLDivElement>(null);
  const follow = useRef(true);
  useEffect(() => {
    const abort = new AbortController();
    const { signal } = abort;
    log.current = new OutputLog();
    follow.current = true;
    setWatching({ kind: "loading" });
    redraw();
    void (async () => {
      // A dropped stream resumes where it stopped; a task the host no longer has does not.
      for (let attempt = 0; !signal.aborted; attempt++) {
        try {
          const stream = client.watchTaskOutput({ conversationId, taskId, from: log.current.end }, { signal });
          for await (const message of stream) {
            attempt = 0;
            for (const chunk of message.chunks) log.current.append(chunk);
            if (message.chunks.length) redraw();
            setWatching({ kind: message.ended ? "ended" : "live" });
            if (message.ended) return;
          }
        } catch (error) {
          if (signal.aborted) return;
          if (isCode(error, Code.NotFound) || attempt >= 4) {
            setWatching({ kind: "failed", error: errorMessage(error) });
            return;
          }
        }
        await wait(500 * 2 ** attempt, signal);
      }
    })();
    return () => abort.abort();
  }, [conversationId, taskId]);
  const runs = log.current.runs();
  useLayoutEffect(() => {
    const el = box.current;
    if (el && follow.current) el.scrollTop = el.scrollHeight;
  });
  const empty = runs.length === 0;
  return (
    <div className="task-output">
      <div className="task-output-head">
        <span>Output</span>
        <span className="task-output-legend">
          stdout · <span className="err">stderr</span>
        </span>
        <button
          type="button"
          className="icon-button task-output-copy"
          aria-label="Copy output"
          title="Copy output"
          disabled={empty}
          onClick={() => {
            void copyText(log.current.text()).then(ok => {
              if (!ok) return;
              setCopied(true);
              setTimeout(() => setCopied(false), 1500);
            });
          }}
        >
          {copied ? <Check size={13} /> : <Copy size={13} />}
        </button>
      </div>
      <div
        ref={box}
        className="task-output-body"
        role="log"
        aria-label="Task output"
        tabIndex={0}
        onScroll={e => {
          const el = e.currentTarget;
          follow.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
        }}
      >
        {log.current.dropped > 0 && <div className="task-output-gap">… {log.current.dropped} earlier lines not shown …</div>}
        {runs.map((run, i) => (
          <Run key={i} run={run} />
        ))}
        {empty && (
          <div className="task-output-empty">
            {watching.kind === "loading" ? "Loading…" : watching.kind === "live" ? "No output yet." : watching.kind === "ended" ? "(no output)" : ""}
          </div>
        )}
      </div>
      {watching.kind === "live" && !empty && (
        <div className="task-output-foot">
          <LoaderCircle size={11} className="animate-spin" aria-hidden="true" /> streaming
        </div>
      )}
      {watching.kind === "failed" && <p className="task-note">Output unavailable: {watching.error}</p>}
    </div>
  );
}

function TaskDetail({ task, conversationId, watch }: { task: TaskInfo; conversationId: string; watch: boolean }) {
  const fields = parsed(task.args);
  const mainKey = fields && (["command", "source"] as const).find(key => typeof fields[key] === "string");
  const rest = fields ? Object.entries(fields).filter(([key]) => key !== mainKey) : [];
  return (
    <div className="task-detail">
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
      {task.argsClipped && <p className="task-note">Long arguments are cut short here.</p>}
      {watch && task.state !== TaskStateKind.QUEUED && <TaskOutput conversationId={conversationId} taskId={task.id} />}
    </div>
  );
}

/**
 * The root's background tasks, in the session panel below the agents: every
 * one newest first with its state, what started it and its time. A task opens
 * to show its command whole and its output, streamed. One opens at a time,
 * and only while the panel is `shown`: each open output is a stream, and a
 * browser has few connections to a host. Read-only: collecting and cancelling
 * stay with the model.
 */
export function TasksSection({ tasks, conversationId, shown = true }: { tasks: Tasks; conversationId: string; shown?: boolean }) {
  const [open, setOpen] = useState(true);
  const [expanded, setExpanded] = useState<bigint | null>(null);
  const [now, setNow] = useState(() => Date.now());
  const running = tasks.list.filter(isOpen).length;
  const ready = tasks.list.filter(task => task.ready).length;
  const ticking = open && running > 0;
  useEffect(() => {
    if (!ticking) return;
    setNow(Date.now());
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [ticking]);
  if (tasks.list.length === 0 && tasks.omitted === 0n) return null;
  const total = BigInt(tasks.list.length) + tasks.omitted;
  const toggle = (id: bigint) => setExpanded(current => (current === id ? null : id));
  return (
    <section className="sp-section sp-card sp-tasks" aria-label="Background tasks">
      <div className="sp-section-row">
        <button className="sp-section-head" aria-expanded={open} onClick={() => setOpen(!open)}>
          <ChevronDown size={13} className={open ? "" : "-rotate-90"} />
          <span className="sp-section-title">Tasks</span>
          <span className="sp-counts">
            {String(total)}
            {running > 0 && <span className="run"> · {running} running</span>}
            {ready > 0 && <span className="ok"> · {ready} ready</span>}
          </span>
        </button>
      </div>
      {open && (
        <>
          <ol className="tasks-list">
            {[...tasks.list].reverse().map(task => {
              const opened = expanded === task.id;
              return (
                <li key={String(task.id)} className="task-row" data-state={stateWord(task)}>
                  <button type="button" className="task-summary" aria-expanded={opened} onClick={() => toggle(task.id)}>
                    <StateIcon task={task} />
                    {/* Opened, the one line becomes the command whole, never a second copy of it. */}
                    <code className="task-command" title={opened ? undefined : taskCommand(task)}>
                      {opened ? fullCommand(task) : taskCommand(task)}
                    </code>
                    <span className="task-meta">
                      <span className="task-state">{stateWord(task)}</span> · {task.tool} · #{String(task.id)} ·{" "}
                      {elapsed(task, tasks, now)}
                    </span>
                  </button>
                  {opened && <TaskDetail task={task} conversationId={conversationId} watch={shown} />}
                </li>
              );
            })}
          </ol>
          {tasks.omitted > 0n && <p className="task-note tasks-omitted">{String(tasks.omitted)} older not shown.</p>}
        </>
      )}
    </section>
  );
}
