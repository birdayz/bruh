# Project schedules

A schedule delivers a message as a non-human request. It can start a fresh
conversation in its project on every run, or target a particular saved
conversation in that project. It does not execute commands directly, impersonate
the user, or bypass pausing, tool authorization or journal ownership. The daemon
owns execution; neither a browser tab nor the creating session needs to stay open.

## Script API

Daemon-owned session roots (including attached terminals) have the `schedule`
namespace. Subagents and standalone sessions do not. Scope is the conversation's
saved project (its starting directory for a new conversation), not a path
supplied to a script or the result of a subsequent `:cd`. All operations,
including history, are scoped to that project.
The grant is fenced to the issuing conversation and task owner. Every schedule
names its target: `"self"` for the issuing conversation (it works before the
first journal write too), `"new"` for a fresh conversation in the project on
every run, or `{ sessionId }` with an ID from `sessions.search`. There is no
default: an absent target once meant a new conversation, and agents that meant
"remind me" lost the reminder to a chat nobody was reading.

```ts
const reminder = await schedule.create({
  name: "Deployment reminder",
  timing: { at: "2027-01-19T14:30:00+01:00" },
  target: "self",
  message: "Remind me to check the deployment.",
});
await schedule.create({
  name: "Hourly status check",
  timing: { cron: "0 * * * *", timezone: "Europe/Berlin" },
  target: "new",
  message: "Check the project's build status and report any failures.",
});
await schedule.update({ id: reminder.id, enabled: false });
const { runs } = await schedule.runs({ errorsOnly: true });
```

- `create` takes a name, message, timing and target.
- `get({id})` returns a schedule and its message. `list({offset?,limit?})`
  lists non-deleted schedules without their message.
- `update({id, name?, message?, timing?, target?, enabled?})` changes supplied
  fields. Use `target: "new"` for a new conversation. Pausing stops future claims,
  not work already claimed. Resuming a cron starts from now; a paused one-off
  resumes only if its time is still in the future. Changing the timing of a
  finished one-off re-arms it unless explicitly paused. To otherwise repeat a
  finished one-off, supply a new time.
- `delete({id})` stops future claims and removes the schedule from the list;
  retained runs are still readable by ID or in project history.
- `runs({id?,errorsOnly?,offset?,limit?})` lists recent runs newest first,
  optionally for one schedule or limited to unsuccessful runs. List and run
  pages default to 20 entries and accept up to 50. Times in results are Unix
  milliseconds. There are at most 100 non-deleted schedules per project and
  the latest 500 terminal runs are retained per project.

One-off times require RFC 3339 with an explicit offset and must be in the future
when set. Cron uses five fields (minute, hour, day of month, month, day of week)
and a required IANA timezone; it follows Croner's wall-clock and daylight-saving
rules. Fixed-time jobs run once in a repeated hour or at the first valid time
after a gap. Interval jobs run on both passes of a repeated hour and skip times
in a gap.

## What a call shows

A `create`, `update` or `delete` that succeeded adds a schedule change to its
script's result (`CodeExecution::schedules`, `ScheduleChange`), as a commit adds
a commit: what the scheduler stored afterwards, not what the call asked for.
It names the action, the schedule's id and name, its timing (the one-off time
as given, or the cron fields and timezone), its target (a new conversation per
run, the calling conversation, or another one by its `sessions` id), its
message, its state and next run, and for a recurring one the three runs after
that. An update that stopped the schedule is `paused`, one that armed it again
(a paused schedule enabled, or a finished one-off given a new time) is
`resumed`, and any other is `updated`; each lists which of name, message,
timing and target differ, with the definition before, so a frontend can say
each one's "from … to …". An update that changed nothing is `updated` with no
fields and no previous definition. The before and after come from the update's
own transaction, so another writer's change cannot fall between them; a
deletion likewise reports the schedule as it was when deleted, with no runs.
Reads (`get`, `list`, `runs`) and failed calls add nothing.

Changes keep the order their calls reached the host (the audit's order),
whatever order they settle in. A result lists the earliest 16 by that order;
the rest are counted (`schedules_omitted`) and shown as a count. While the
script runs at most 16 are held: a later change displaces none, an earlier one
displaces the latest held, and either way the one not kept is only counted. An
update that resubmits the timing a schedule already has is no timing change:
a run it owes stays owed. A change's following runs count from the time of the
call, so an overdue run is listed once as next and the missed ones not at all.
`finished` means no further occurrence (a one-off whose run was claimed), not
that the run succeeded; its runs say that.
Times are within what a protobuf Timestamp holds: the scheduler refuses one
past the year 9999 UTC, and a change carrying such a time anyway omits it
rather than failing the response.

The web shows each change as a card under the script ([web § Protocol](web.md#protocol)
carries it as a `Schedule` effect). Closed, it is one row, wrapping only when
narrow: "Schedule created" (changed, unchanged, paused, resumed, deleted), the
name, the cron fields and timezone as written (in words on hover, only for
shapes whose words are exact) or the one-off time as given, the next run as an
absolute time in the schedule's own timezone (a one-off's next run is its time
as given, shown once), and the target. Run times that read alike (both passes
of a repeated hour) carry their UTC offset, and a run in another year its year. A schedule
with no further runs says so (without claiming its run succeeded). An update
adds a line per changed field, from → to; a field whose previous value is
unknown (absent, blank, or an unspecified target) is shown as it is. Open: the message (the old one too when it changed), the
following runs and the id. A timezone the browser does not know is shown in UTC,
said so.

## Execution and history

The daemon keeps schedules and run history in the private session directory,
under `.schedules/`. One worker per directory claims due work and commits the
run and next time together before dispatch. There is at most one in-flight run
per schedule and a bounded number across the worker. Missed cron times coalesce
into at most one overdue run; an overdue one-off fires once. An interrupted or
uncertain in-flight run is recorded, never replayed automatically.

For a saved target, the daemon uses its live owner or reopens the exact saved
journal through the normal lease path. Live standalone sessions with a messaging
endpoint receive the request through session messaging. The daemon never takes
a journal another process owns. Missing targets, changed project scope and
construction errors fail the run rather than creating a fallback conversation.
Project jobs start in the project's existing directory using the daemon's normal
defaults.

Runs track the outcome of the root turn consuming the request (which may already
be in progress), not individual tool calls or downstream subagent work. A queued
request remains pending until that turn completes, fails, stops or is discarded.
The dashboard shows schedules, next times, per-schedule and project-wide recent
runs, unsuccessful outcomes, and conversation links when available. The home
page shows recent runs across all projects. The dashboard uses
read-only authenticated project views; the agent manages schedules through the
script capability.
