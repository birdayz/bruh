import { timestampMs } from "@bufbuild/protobuf/wkt";
import { CalendarClockIcon, ChevronDownIcon } from "lucide-react";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import {
  Schedule_Action as Action, Schedule_Field as Field, Schedule_State as State, Schedule_Target_Kind as Kind,
  type Schedule_Cron as Cron, type Schedule_Target as Target,
} from "@/gen/bruh/web/v1/effects_pb";
import type { Schedule } from "@/lib/chat";
import { describeCron } from "@/lib/cron";

const ACTIONS: Partial<Record<Action, [label: string, tone: string]>> = {
  [Action.CREATED]: ["Schedule created", "created"],
  [Action.UPDATED]: ["Schedule changed", "updated"],
  [Action.PAUSED]: ["Schedule paused", "paused"],
  [Action.RESUMED]: ["Schedule resumed", "resumed"],
  [Action.DELETED]: ["Schedule deleted", "deleted"],
};

/**
 * A run time in the schedule's own timezone, absolute: it stays true however
 * long the transcript is open or replayed. A zone this browser does not know
 * (older timezone data) is shown in UTC, said so.
 */
function when(ms: number, timeZone?: string) {
  const format = (zone?: string) => new Intl.DateTimeFormat("en-GB", {
    timeZone: zone, weekday: "short", day: "numeric", month: "short", hour: "2-digit", minute: "2-digit",
  }).format(new Date(ms));
  try {
    return format(timeZone);
  } catch {
    return `${format("UTC")} UTC`;
  }
}

/** A one-off time as it was given, offset and all: `2027-01-19 14:30 +01:00`. */
function asGiven(at: string) {
  const match = /^(\d{4}-\d{2}-\d{2})[Tt ](\d{2}:\d{2})(:\d{2}(?:\.\d+)?)?(Z|z|[+-]\d{2}:\d{2})$/.exec(at);
  if (!match) return at;
  const [, date, time, seconds, offset] = match;
  const secs = seconds && seconds !== ":00" ? seconds : "";
  return `${date} ${time}${secs} ${offset.toUpperCase() === "Z" ? "UTC" : offset}`;
}

type Timing = Schedule["timing"];

/** The timing as written: the cron fields and zone (in words on hover), or the one-off time. */
function TimingText({ timing, zone = true }: { timing: Timing | { case: "cron"; value: Cron }; zone?: boolean }) {
  if (timing.case === "cron") {
    const { expression, timezone } = timing.value;
    return (
      <span className="schedule-card-timing" title={describeCron(expression)}>
        <code>{expression}</code>{zone && ` ${timezone}`}
      </span>
    );
  }
  if (timing.case === "at") return <span className="schedule-card-timing">at {asGiven(timing.value)}</span>;
  return null;
}

const targetText = (target?: Target) =>
  target?.kind === Kind.THIS ? "this chat" : target?.kind === Kind.SESSION ? target.sessionId : "new chat";

/**
 * A project schedule a call created, changed, paused, resumed or deleted, as
 * the scheduler stored it afterwards. Closed: what happened, the timing, the
 * next run and where it goes; an update also says what each changed field was
 * and is. Open: the message and the runs after the next.
 */
export function ScheduleCard({ schedule }: { schedule: Schedule }) {
  const { action, name, message, timing, target, previous } = schedule;
  const changed = new Set(schedule.changed);
  const unchanged = action === Action.UPDATED && changed.size === 0;
  const [label, tone] = unchanged ? ["Schedule unchanged", "updated"] : ACTIONS[action] ?? ["Schedule", "updated"];
  const deleted = action === Action.DELETED;
  const zone = timing.case === "cron" ? timing.value.timezone : undefined;
  const nextAt = schedule.nextAt && !deleted ? timestampMs(schedule.nextAt) : undefined;
  // A field is said as from → to only when what it was is known; else as it is.
  const diff = (field: Field) => !!previous && changed.has(field);
  const sameZone = timing.case === "cron" && previous?.timing.case === "cron" && previous.timing.value.timezone === timing.value.timezone;
  const rows = previous ? [
    diff(Field.TIMING) && previous.timing.case && (
      <li key="timing"><span>{timing.case === "cron" && previous.timing.case === "cron" ? "cron" : "timing"}</span>
        <TimingText timing={previous.timing} zone={!sameZone} /><span aria-label="to">→</span><TimingText timing={timing} /></li>
    ),
    diff(Field.TARGET) && (
      <li key="target"><span>target</span><span>{targetText(previous.target)}</span><span aria-label="to">→</span><span>{targetText(target)}</span></li>
    ),
    diff(Field.NAME) && (
      <li key="name"><span>name</span><span>{previous.name}</span><span aria-label="to">→</span><span>{name}</span></li>
    ),
    diff(Field.MESSAGE) && <li key="message"><span>message</span><span>changed, see below</span></li>,
  ].filter(Boolean) : [];
  const upcoming = schedule.upcoming.map(timestampMs);
  return (
    <Collapsible className="schedule-card" data-action={tone}>
      <CollapsibleTrigger className="schedule-card-header" aria-label={`${label}: ${name}`}>
        <span className="schedule-card-icon" aria-hidden><CalendarClockIcon size={14} /></span>
        <span className="schedule-card-summary">
          <span className="schedule-card-label">{label}</span>
          <span className="schedule-card-name">{name}</span>
          {!diff(Field.TIMING) && <TimingText timing={timing} />}
          {nextAt !== undefined && (
            <time className="schedule-card-next" dateTime={new Date(nextAt).toISOString()}>next {when(nextAt, zone)}</time>
          )}
          {!diff(Field.TARGET) && <span className="schedule-card-target">→ {targetText(target)}</span>}
          {schedule.state === State.PAUSED && !deleted && action !== Action.PAUSED && <span className="schedule-card-state">paused</span>}
        </span>
        <ChevronDownIcon className="schedule-card-chevron" size={14} aria-hidden />
      </CollapsibleTrigger>
      {rows.length > 0 && <ul className="schedule-card-diff">{rows}</ul>}
      <CollapsibleContent className="schedule-card-content">
        {diff(Field.MESSAGE) && <p className="schedule-card-message" data-was="">{previous!.message}</p>}
        <p className="schedule-card-message">{message}</p>
        {upcoming.length > 0 && (
          <p className="schedule-card-runs">then {upcoming.map((ms) => when(ms, zone)).join(" · ")}</p>
        )}
        <p className="schedule-card-id">id <code>{schedule.id}</code></p>
      </CollapsibleContent>
    </Collapsible>
  );
}
