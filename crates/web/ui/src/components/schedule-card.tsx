import { useState } from "react";
import { timestampMs } from "@bufbuild/protobuf/wkt";
import {
  AlarmClockIcon, ArrowRightIcon, CalendarSyncIcon, MessageSquareTextIcon, PauseIcon, PlayIcon, Trash2Icon,
} from "lucide-react";
import {
  Schedule_Action as Action, Schedule_Field as Field, Schedule_State as State, Schedule_Target_Kind as Kind,
} from "@/gen/bruh/web/v1/effects_pb";
import type { Schedule } from "@/lib/chat";
import { describeCron } from "@/lib/cron";

const ACTIONS: Partial<Record<Action, string>> = {
  [Action.CREATED]: "Scheduled",
  [Action.UPDATED]: "Changed schedule",
  [Action.PAUSED]: "Paused schedule",
  [Action.RESUMED]: "Resumed schedule",
  [Action.DELETED]: "Deleted schedule",
};
const TONES: Partial<Record<Action, string>> = {
  [Action.CREATED]: "created",
  [Action.UPDATED]: "updated",
  [Action.PAUSED]: "paused",
  [Action.RESUMED]: "resumed",
  [Action.DELETED]: "deleted",
};
const FIELDS: Partial<Record<Field, string>> = {
  [Field.NAME]: "name",
  [Field.MESSAGE]: "message",
  [Field.TIMING]: "timing",
  [Field.TARGET]: "target",
};

const relative = new Intl.RelativeTimeFormat("en", { numeric: "auto" });
/** "in 42 minutes", "in 3 hours", "tomorrow": how far off, roughly. */
function fromNow(ms: number, now = Date.now()) {
  const minutes = Math.round((ms - now) / 60_000);
  if (Math.abs(minutes) < 60) return relative.format(minutes, "minute");
  const hours = Math.round(minutes / 60);
  if (Math.abs(hours) < 24) return relative.format(hours, "hour");
  return relative.format(Math.round(hours / 24), "day");
}

/** A time as the schedule keeps it: in its own timezone, which it names when it is not the reader's. */
function when(ms: number, timeZone?: string, withDay = true) {
  const local = Intl.DateTimeFormat().resolvedOptions().timeZone;
  const zone = timeZone && timeZone !== local ? timeZone : undefined;
  const format = new Intl.DateTimeFormat("en-GB", {
    timeZone: zone, hour: "2-digit", minute: "2-digit",
    ...(withDay && { weekday: "short", day: "numeric", month: "short" }),
  });
  return format.format(new Date(ms));
}

/** One-off times keep the offset they were given in; the reader sees them in their own zone. */
function once(at: string) {
  const ms = Date.parse(at);
  return Number.isNaN(ms) ? at : `Once, ${when(ms)}`;
}

/**
 * A project schedule a call created, changed, paused, resumed or deleted, as
 * the scheduler stored it afterwards: when it runs, where its message goes,
 * the message itself, and when it runs next.
 */
export function ScheduleCard({ schedule }: { schedule: Schedule }) {
  const [full, setFull] = useState(false);
  const { action, name, message, timing, target } = schedule;
  const deleted = action === Action.DELETED;
  const paused = schedule.state === State.PAUSED;
  const finished = schedule.state === State.FINISHED;
  const cron = timing.case === "cron" ? timing.value : undefined;
  const zone = cron?.timezone;
  const nextAt = schedule.nextAt && timestampMs(schedule.nextAt);
  const upcoming = schedule.upcoming.map(timestampMs);
  const changed = schedule.changed.flatMap((field) => FIELDS[field] ?? []);
  const verb = ACTIONS[action] ?? "Schedule";
  const Icon = deleted ? Trash2Icon : action === Action.PAUSED ? PauseIcon : action === Action.RESUMED ? PlayIcon : cron ? CalendarSyncIcon : AlarmClockIcon;
  const words = cron && describeCron(cron.expression);
  const timingText = cron ? words ?? `Cron ${cron.expression}` : timing.case === "at" ? once(timing.value) : "No timing";
  const targetText = target?.kind === Kind.THIS ? "This conversation"
    : target?.kind === Kind.SESSION ? `Conversation ${target.sessionId}`
    : cron ? "A new conversation each run" : "A new conversation";
  const long = message.length > 160 || message.includes("\n");
  return (
    <article className="schedule-card" data-action={TONES[action] ?? "updated"} aria-label={`${verb}: ${name}`}>
      <header className="schedule-card-header">
        <span className="schedule-card-icon" aria-hidden><Icon size={15} /></span>
        <div className="schedule-card-title">
          <span className="schedule-card-verb">{verb}</span>
          <span className="schedule-card-name">{name}</span>
        </div>
        {!deleted && (paused || finished) && (
          <span className="schedule-card-state">{paused ? "Paused" : "Done"}</span>
        )}
      </header>
      <dl className="schedule-card-facts">
        <div data-changed={changed.includes("timing") || undefined}>
          <dt>When</dt>
          <dd>
            <span>{timingText}</span>
            {cron && <code className="schedule-card-cron" title={words ? "Cron expression" : undefined}>{cron.expression}</code>}
            {zone && <span className="schedule-card-zone">{zone}</span>}
          </dd>
        </div>
        <div data-changed={changed.includes("target") || undefined}>
          <dt>To</dt>
          <dd><ArrowRightIcon size={12} aria-hidden className="schedule-card-arrow" />{targetText}</dd>
        </div>
      </dl>
      <blockquote className="schedule-card-message" data-changed={changed.includes("message") || undefined} data-full={full || undefined}>
        <MessageSquareTextIcon size={13} aria-hidden />
        <p>{message}</p>
      </blockquote>
      {long && (
        <button type="button" className="text-button schedule-card-more" aria-expanded={full} onClick={() => setFull(!full)}>
          {full ? "Show less" : "Show full message"}
        </button>
      )}
      {!deleted && nextAt !== undefined && (
        <div className="schedule-card-next">
          <span className="schedule-card-next-label">Next</span>
          <time dateTime={new Date(nextAt).toISOString()} title={new Date(nextAt).toLocaleString()}>
            {when(nextAt, zone)}
          </time>
          <span className="schedule-card-relative">{fromNow(nextAt)}</span>
          {upcoming.length > 0 && (
            <span className="schedule-card-then">
              then {upcoming.map((ms) => when(ms, zone, sameDay(ms, nextAt, zone) ? false : true)).join(", ")}
            </span>
          )}
        </div>
      )}
      {(changed.length > 0 || deleted) && (
        <footer className="schedule-card-footer">
          {changed.length > 0 && <span>Changed {andList(changed)}</span>}
          {deleted && <span>No further runs. Past runs stay in the project's history.</span>}
        </footer>
      )}
    </article>
  );
}

const andList = (words: string[]) => (words.length < 2 ? words.join("") : `${words.slice(0, -1).join(", ")} and ${words.at(-1)}`);

function sameDay(a: number, b: number, timeZone?: string) {
  const day = new Intl.DateTimeFormat("en-CA", { timeZone, year: "numeric", month: "2-digit", day: "2-digit" });
  return day.format(new Date(a)) === day.format(new Date(b));
}
