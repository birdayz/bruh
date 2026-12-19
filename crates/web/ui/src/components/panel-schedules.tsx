/**
 * The right panel's schedules: the conversation's project schedules
 * (docs/specs/project-schedules.md), polled from the dashboard's read-only
 * view while the panel shows, and again whenever the root's turn changes
 * state (a script may have just created one). None: nothing is shown.
 */
import { useEffect, useState } from "react";
import { CalendarCheck, CalendarClock, ChevronDown, CirclePause } from "lucide-react";
import { api } from "@/lib/api";
import { describeCron } from "@/lib/cron";

export type PanelSchedule = {
  id: string;
  name: string;
  timing: { at: string } | { cron: string; timezone: string };
  target: { sessionId: string | null; conversationId?: string | null };
  state: "active" | "paused" | "finished";
  nextAt: number | null;
};

const POLL_MS = 15000;
const ORDER = { active: 0, paused: 1, finished: 2 } as const;

/** Active first by next run, then paused, then finished; by name within each. */
export function orderSchedules(list: PanelSchedule[]): PanelSchedule[] {
  return [...list].sort(
    (a, b) =>
      ORDER[a.state] - ORDER[b.state] ||
      (a.nextAt ?? Infinity) - (b.nextAt ?? Infinity) ||
      a.name.localeCompare(b.name),
  );
}

/** "now", "in 40s", "in 3m", "in 2h 05m", "in 3d": how soon, in a few characters. */
export function until(at: number, now = Date.now()): string {
  const s = Math.round((at - now) / 1000);
  if (s < 5) return "due now";
  if (s < 60) return `in ${s}s`;
  if (s < 3600) return `in ${Math.floor(s / 60)}m`;
  if (s < 86400) return `in ${Math.floor(s / 3600)}h ${String(Math.floor(s / 60) % 60).padStart(2, "0")}m`;
  return `in ${Math.floor(s / 86400)}d`;
}

const STATE_ICON = {
  active: <CalendarClock size={13} aria-label="Active" />,
  paused: <CirclePause size={13} aria-label="Paused" />,
  finished: <CalendarCheck size={13} aria-label="No further runs" />,
};

export function SchedulesSection({
  project,
  conversationId,
  shown,
  refresh,
  onOpen,
}: {
  /** The conversation's saved project: where its schedules live. */
  project: string;
  conversationId: string;
  /** On screen: polled only then. */
  shown: boolean;
  /** Fetches again whenever this changes. */
  refresh?: unknown;
  onOpen: (id: string) => void;
}) {
  const [open, setOpen] = useState(true);
  const [loaded, setLoaded] = useState<{ project: string; schedules: PanelSchedule[] }>();
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!project || !shown) return;
    const controller = new AbortController();
    let next: ReturnType<typeof setTimeout>;
    const query = new URLSearchParams({ project, limit: "50" });
    async function poll() {
      try {
        const data = await api<{ schedules: PanelSchedule[] }>(`schedules?${query}`, {
          signal: AbortSignal.any([controller.signal, AbortSignal.timeout(15000)]),
        });
        if (!controller.signal.aborted) {
          setLoaded({ project, schedules: data.schedules });
          setNow(Date.now());
        }
      } catch {
        // Keep what was shown; the next poll tries again.
      } finally {
        if (!controller.signal.aborted) next = setTimeout(poll, POLL_MS);
      }
    }
    void poll();
    return () => {
      controller.abort();
      clearTimeout(next);
    };
  }, [project, shown, refresh]);
  const schedules = loaded?.project === project ? orderSchedules(loaded.schedules) : [];
  if (!schedules.length) return null;
  const paused = schedules.filter((s) => s.state === "paused").length;
  const active = schedules.filter((s) => s.state === "active").length;
  return (
    <section className="sp-section sp-card sp-schedules" aria-label="Schedules">
      <div className="sp-section-row">
        <button className="sp-section-head" aria-expanded={open} onClick={() => setOpen(!open)}>
          <ChevronDown size={13} className={open ? "" : "-rotate-90"} />
          <span className="sp-section-title">Schedules</span>
          <span className="sp-counts">
            {schedules.length}
            {active > 0 && active < schedules.length && <span className="ok"> · {active} active</span>}
            {paused > 0 && <span className="warn"> · {paused} paused</span>}
          </span>
        </button>
      </div>
      {open && (
        <ul className="sp-schedule-list">
          {schedules.map((s) => {
            const target = s.target.conversationId ?? null;
            const cron = "cron" in s.timing ? s.timing : null;
            const next = s.state === "active" && s.nextAt !== null ? new Date(s.nextAt) : null;
            const details = [
              s.name,
              cron ? `${cron.cron} (${cron.timezone})${describeCron(cron.cron) ? `: ${describeCron(cron.cron)}` : ""}` : `once, at ${"at" in s.timing ? s.timing.at : ""}`,
              next ? `next ${next.toLocaleString()}` : s.state === "paused" ? "paused" : "no further runs",
            ].join("\n");
            return (
              <li key={s.id} className="sp-schedule" data-state={s.state} title={details}>
                {STATE_ICON[s.state]}
                <span className="sp-schedule-name">{s.name}</span>
                <span className="sp-schedule-meta">
                  {cron ? <code>{cron.cron}</code> : "once"}
                  {" · "}
                  {next ? (
                    <time dateTime={next.toISOString()}>{until(next.getTime(), now)}</time>
                  ) : (
                    <span className="sp-schedule-state">{s.state === "paused" ? "paused" : "done"}</span>
                  )}
                  {" · "}
                  {target === null ? (
                    "new chat"
                  ) : target === conversationId ? (
                    "this chat"
                  ) : (
                    <button type="button" className="sp-schedule-open" onClick={() => onOpen(target)}>
                      other chat
                    </button>
                  )}
                </span>
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}
