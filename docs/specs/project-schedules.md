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
The grant is fenced to the issuing conversation and task owner. Existing target
IDs come from `sessions.search`; `"self"` also works before the first journal
write. An absent target means a new conversation in the project.

```ts
const reminder = await schedule.create({
  name: "Deployment reminder",
  timing: { at: "2027-01-19T14:30:00+01:00" },
  target: { sessionId: "self" },
  message: "Remind me to check the deployment.",
});
await schedule.create({
  name: "Hourly status check",
  timing: { cron: "0 * * * *", timezone: "Europe/Berlin" },
  message: "Check the project's build status and report any failures.",
});
await schedule.update({ id: reminder.id, enabled: false });
const { runs } = await schedule.runs({ errorsOnly: true });
```

- `create` takes a name, message, timing and optional target.
- `get({id})` returns a schedule and its message. `list({offset?,limit?})`
  lists non-deleted schedules without their message.
- `update({id, name?, message?, timing?, target?, enabled?})` changes supplied
  fields. Use `target: {}` for a new conversation. Pausing stops future claims,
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
It names the action (created; paused or resumed when an update stopped or
re-armed it; deleted; otherwise updated), the schedule's id and name, its
timing (the one-off time as given, or the cron fields and timezone), its target
(a new conversation per run, the calling conversation, or another one by its
`sessions` id), its message, its state and next run, and for a recurring one
the three runs after that. An update also lists which of name, message, timing
and target differ, and what the definition was before, so a frontend can say
each one's "from … to …". A deleted schedule keeps the definition it had and has no
next run. Reads (`get`, `list`, `runs`) and failed calls add nothing. The
web shows each change as a card under the script
([web § Protocol](web.md#protocol) carries it as a `Schedule` effect), one
line closed: "Schedule created" (changed, paused, resumed, deleted) and its
name, then the cron fields and timezone as written (in words on hover, for the
common shapes only), the next run and the target; for an update, each changed
field from → to instead. Open: the message and the following runs.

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
