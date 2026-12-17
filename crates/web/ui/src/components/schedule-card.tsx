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

const relative = new Intl.RelativeTimeFormat("en", { numeric: "auto", style: "short" });
function fromNow(ms: number) {
  const minutes = Math.round((ms - Date.now()) / 60_000);
  if (Math.abs(minutes) < 60) return relative.format(minutes, "minute");
  const hours = Math.round(minutes / 60);
  if (Math.abs(hours) < 24) return relative.format(hours, "hour");
  return relative.format(Math.round(hours / 24), "day");
}

/** In the schedule's own timezone. */
const when = (ms: number, timeZone?: string) =>
  new Intl.DateTimeFormat("en-GB", { timeZone, weekday: "short", day: "numeric", month: "short", hour: "2-digit", minute: "2-digit" })
    .format(new Date(ms));

type Timing = Schedule["timing"];

/** The timing as written: the cron fields (in words on hover) or the one-off time. */
function TimingText({ timing, zone = true }: { timing: Timing | { case: "cron"; value: Cron }; zone?: boolean }) {
  if (timing.case === "cron") {
    const { expression, timezone } = timing.value;
    return (
      <span className="schedule-card-timing" title={describeCron(expression)}>
        <code>{expression}</code>{zone && ` ${timezone}`}
      </span>
    );
  }
  if (timing.case === "at") {
    const at = Date.parse(timing.value);
    return <span className="schedule-card-timing" title={timing.value}>at {Number.isNaN(at) ? timing.value : when(at)}</span>;
  }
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
  const [label, tone] = ACTIONS[action] ?? ["Schedule", "updated"];
  const deleted = action === Action.DELETED;
  const zone = timing.case === "cron" ? timing.value.timezone : undefined;
  const nextAt = schedule.nextAt && !deleted ? timestampMs(schedule.nextAt) : undefined;
  const changed = new Set(schedule.changed);
  // Same zone on both sides: said once, after the new cron.
  const sameZone = timing.case === "cron" && previous?.timing.case === "cron" && previous.timing.value.timezone === timing.value.timezone;
  const diffs = previous ? [
    changed.has(Field.TIMING) && previous.timing.case && (
      <li key="timing"><span>{timing.case === "cron" && previous.timing.case === "cron" ? "cron" : "timing"}</span>
        <TimingText timing={previous.timing} zone={!sameZone} /><span aria-label="to">→</span><TimingText timing={timing} /></li>
    ),
    changed.has(Field.TARGET) && (
      <li key="target"><span>target</span><span>{targetText(previous.target)}</span><span aria-label="to">→</span><span>{targetText(target)}</span></li>
    ),
    changed.has(Field.NAME) && (
      <li key="name"><span>name</span><span>{previous.name}</span><span aria-label="to">→</span><span>{name}</span></li>
    ),
    changed.has(Field.MESSAGE) && <li key="message"><span>message</span><span>changed (see below)</span></li>,
  ].filter(Boolean) : [];
  const upcoming = schedule.upcoming.map(timestampMs);
  return (
    <Collapsible className="schedule-card" data-action={tone}>
      <CollapsibleTrigger className="schedule-card-header" aria-label={`${label}: ${name}`}>
        <span className="schedule-card-icon" aria-hidden><CalendarClockIcon size={14} /></span>
        <span className="schedule-card-title">
          <span className="schedule-card-line">
            <span className="schedule-card-label">{label}</span>
            <span className="schedule-card-name">{name}</span>
          </span>
          <span className="schedule-card-meta">
            {!changed.has(Field.TIMING) && <TimingText timing={timing} />}
            {nextAt !== undefined && (
              <time dateTime={new Date(nextAt).toISOString()} title={when(nextAt, zone)}>next {fromNow(nextAt)}</time>
            )}
            {!changed.has(Field.TARGET) && <span>→ {targetText(target)}</span>}
            {schedule.state === State.PAUSED && !deleted && action !== Action.PAUSED && <span>paused</span>}
          </span>
        </span>
        <ChevronDownIcon className="schedule-card-chevron" size={14} aria-hidden />
      </CollapsibleTrigger>
      {diffs.length > 0 && <ul className="schedule-card-diff">{diffs}</ul>}
      <CollapsibleContent className="schedule-card-content">
        {changed.has(Field.MESSAGE) && previous && <p className="schedule-card-message" data-was="">{previous.message}</p>}
        <p className="schedule-card-message">{message}</p>
        {upcoming.length > 0 && (
          <p className="schedule-card-runs">then {upcoming.map((ms) => when(ms, zone)).join(" · ")}</p>
        )}
        <p className="schedule-card-id">id <code>{schedule.id}</code></p>
      </CollapsibleContent>
    </Collapsible>
  );
}
