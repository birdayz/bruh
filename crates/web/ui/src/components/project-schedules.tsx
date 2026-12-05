import { useEffect, useRef, useState } from "react";
import { api } from "../lib/api";
import "./project-schedules.css";

type Schedule = {
  id: string;
  name: string;
  timing: { at: string } | { cron: string; timezone: string };
  target: { sessionId: string | null };
  state: "active" | "paused" | "finished";
  nextAt: number | null;
};
type Run = {
  id: string;
  project?: string;
  name: string;
  scheduledAt: number;
  startedAt: number;
  finishedAt: number | null;
  status: "running" | "completed" | "failed" | "stopped" | "discarded" | "interrupted";
  conversationId: string | null;
  error: string | null;
};
type Page = { nextOffset: number | null };
const SIZE = 20;
const statuses = {
  active: "Active", paused: "Paused", finished: "Finished",
  running: "In progress", completed: "Completed", failed: "Failed",
  stopped: "Stopped", discarded: "Discarded", interrupted: "Interrupted",
};

function usePage<T extends Page>(url: string) {
  const [state, setState] = useState<{ url: string; data?: T; error?: string }>();
  useEffect(() => {
    const controller = new AbortController();
    let next: ReturnType<typeof setTimeout>;
    async function refresh() {
      try {
        const data = await api<T>(url, {
          signal: AbortSignal.any([controller.signal, AbortSignal.timeout(15000)]),
        });
        if (!controller.signal.aborted) setState({ url, data });
      } catch (error) {
        if (!controller.signal.aborted) {
          setState({ url, error: error instanceof Error ? error.message : "Could not load data" });
        }
      } finally {
        if (!controller.signal.aborted) next = setTimeout(refresh, 5000);
      }
    }
    void refresh();
    return () => { controller.abort(); clearTimeout(next); };
  }, [url]);
  return state?.url === url ? state : undefined;
}

const dateFormat = new Intl.DateTimeFormat(undefined, {
  dateStyle: "medium", timeStyle: "short",
});
function When({ at }: { at: number }) {
  const date = new Date(at);
  return <time dateTime={date.toISOString()}>{dateFormat.format(date)}</time>;
}

function Pager({ offset, next, onPage }: {
  offset: number;
  next: number | null;
  onPage: (offset: number) => void;
}) {
  if (!offset && next === null) return null;
  return <div className="schedule-actions">
    <button type="button" disabled={!offset} onClick={() => onPage(Math.max(0, offset - SIZE))}>Previous</button>
    <button type="button" disabled={next === null} onClick={() => next !== null && onPage(next)}>Next</button>
  </div>;
}

function SchedulePanel({ project, onOpen }: { project: string; onOpen: (id: string) => void }) {
  const [scheduleOffset, setScheduleOffset] = useState(0);
  const [selected, setSelected] = useState<{ id: string; name: string }>();
  const history = useRef<HTMLDivElement>(null);
  const scheduleQuery = new URLSearchParams({ project, offset: String(scheduleOffset) });
  const schedules = usePage<Page & { schedules: Schedule[] }>(`schedules?${scheduleQuery}`);
  function filter(schedule?: Schedule) {
    setSelected(schedule && { id: schedule.id, name: schedule.name });
    if (schedule) history.current?.scrollIntoView?.({ block: "start" });
  }
  return <div className="schedule-panel">
    {schedules?.error && <p role="alert">Could not load schedules: {schedules.error}</p>}
    {!schedules && <p>Loading schedules…</p>}
    {schedules?.data && (
      <>
        {schedules.data.schedules.length === 0 && <p>{scheduleOffset ? "No more schedules." : "No schedules."}</p>}
        <ul className="schedule-rows">
          {schedules.data.schedules.map((schedule) => (
            <li key={schedule.id}>
              <div className="schedule-row-head"><strong>{schedule.name}</strong><span>{statuses[schedule.state]}</span></div>
              <div className="schedule-meta">
                {"cron" in schedule.timing
                  ? <span><code>{schedule.timing.cron}</code> · {schedule.timing.timezone}</span>
                  : <span>One time · <time dateTime={schedule.timing.at}>{schedule.timing.at}</time></span>}
                <span>{schedule.target.sessionId ? "Existing conversation" : "New conversation"}</span>
                {schedule.nextAt !== null && <span>Next: <When at={schedule.nextAt} /></span>}
              </div>
              <button type="button" aria-pressed={selected?.id === schedule.id}
                aria-label={`Runs for ${schedule.name}`} onClick={() => filter(selected?.id === schedule.id ? undefined : schedule)}>
                View runs
              </button>
            </li>
          ))}
        </ul>
        <Pager offset={scheduleOffset} next={schedules.data.nextOffset} onPage={setScheduleOffset} />
      </>
    )}
    <div ref={history}>
      <RecentRuns key={selected?.id} project={project} selected={selected} onClear={() => filter()} onOpen={onOpen} />
    </div>
  </div>;
}

function RecentRuns({ project, selected, onClear, onOpen }: {
  project?: string;
  selected?: { id: string; name: string };
  onClear?: () => void;
  onOpen: (id: string) => void;
}) {
  const [runOffset, setRunOffset] = useState(0);
  const [errorsOnly, setErrorsOnly] = useState(false);
  const runQuery = new URLSearchParams({ offset: String(runOffset), errorsOnly: String(errorsOnly) });
  if (project) runQuery.set("project", project);
  if (selected) runQuery.set("id", selected.id);
  const runs = usePage<Page & { runs: Run[] }>(`schedule-runs?${runQuery}`);
  return <>
    <div className="schedule-history-head">
      {project && <h3>Recent runs{selected ? `: ${selected.name}` : ""}</h3>}
      <div className="schedule-actions">
        {selected && <button type="button" onClick={onClear}>All schedules</button>}
        <label><input type="checkbox" checked={errorsOnly} onChange={(event) => {
          setErrorsOnly(event.target.checked);
          setRunOffset(0);
        }} /> Errors only</label>
      </div>
    </div>
    {runs?.error && <p role="alert">Could not load runs: {runs.error}</p>}
    {!runs && <p>Loading runs…</p>}
    {runs?.data && (
      <>
        {runs.data.runs.length === 0 && <p>{runOffset ? "No more runs." : errorsOnly ? "No unsuccessful runs." : "No runs yet."}</p>}
        <ul className="schedule-rows">
          {runs.data.runs.map((run) => (
            <li key={run.id}>
              <div className="schedule-row-head"><strong>{run.name}</strong><span>{statuses[run.status]}</span></div>
              <div className="schedule-meta">
                {run.project && <span>{run.project}</span>}
                <span>Due: <When at={run.scheduledAt} /></span>
                <span>Started: <When at={run.startedAt} /></span>
                {run.finishedAt !== null && <span>Ended: <When at={run.finishedAt} /></span>}
              </div>
              {run.error && <p className="schedule-error">{run.error}</p>}
              {run.conversationId && <button type="button" onClick={() => run.conversationId && onOpen(run.conversationId)}>Open conversation</button>}
            </li>
          ))}
        </ul>
        <Pager offset={runOffset} next={runs.data.nextOffset} onPage={setRunOffset} />
      </>
    )}
  </>;
}

export function ProjectSchedules({ project, onOpen }: { project?: string; onOpen: (id: string) => void }) {
  const [open, setOpen] = useState(false);
  return <details className="project-schedules" onToggle={(event) => setOpen(event.currentTarget.open)}>
    <summary>{project ? "Schedules" : "Recent scheduled runs"}</summary>
    {open && (project
      ? <SchedulePanel key={project} project={project} onOpen={onOpen} />
      : <div className="schedule-panel"><RecentRuns onOpen={onOpen} /></div>)}
  </details>;
}
